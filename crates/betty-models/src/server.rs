//! Server care: starting, stopping and watching over the model server a profile talks to.
//!
//! Local model servers (llama.cpp's server, Strata, vLLM, Ollama) are long-running programs that someone has to start,
//! that take minutes to load a big model, and that sometimes crash. A profile can carry a `[server]` table saying how
//! to start its server (and, optionally, how to stop it and how to tell that it is ready). With one, the client gets a
//! [`ServerKeeper`], which:
//!
//! - starts the server when asked (or by itself at the start of a session, with `auto_start`), writing its output to a
//!   log file, and waits until it answers before saying it is ready;
//! - stops it again: with the profile's `stop` command if it has one, otherwise by sending SIGTERM to the process
//!   group Betty started it in, then SIGKILL after a grace period;
//! - holds requests while the server comes back instead of failing them. When a request can't reach the server and
//!   the server Betty started has exited, the keeper restarts it (unless the profile says `restart = false`), waits
//!   for it to answer, and the client sends the request again. When the server isn't one Betty started, the keeper
//!   waits a short while (`hold`) for it to come back, because someone may be restarting it by hand. A request is only
//!   ever sent again when nothing of its reply had arrived, the same rule the client's retries follow.
//!
//! A server Betty started is recorded next to its log (`<log>.pid`: its process id and start time), so that every
//! other run of Betty that uses it knows about it too. A later one can find and stop it, sure that it is the same
//! process before signalling it. A session that saw it running, and now finds its process gone, knows that it crashed
//! and starts it again. When a person stops it, the record says so instead, and nobody starts it again unasked. A lock
//! beside it (`<log>.lock`) keeps two runs from starting the same server at the same moment: the second one waits for
//! the first one's.
//!
//! A `[server]` table is a command Betty runs, so it is honoured only in profiles from places the person controls:
//! their own profiles folder, a project they trust, or a file outside the current project. [`Profile::find`] decides
//! that and records it in [`Profile::server_allowed`]; a profile read any other way never starts anything.
//!
//! The keeper is cancel-safe: everything it has started is kept in its own state rather than in the future that is
//! waiting, so dropping a request partway through a restart leaves the server tracked (and stopped at the end of the
//! session) rather than lost.

use crate::profile::{Api, Profile};
use betty_core::ServerState;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    fmt,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, RwLock,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

/// A function that hears what the keeper is doing: where the server stands, and that in words for the person ("The
/// model server stopped; restarting it").
pub type Notify = Arc<dyn Fn(ServerState, String) + Send + Sync>;

/// A profile's `[server]` table: how to start and stop the model server, and how patient to be with it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// The command line that starts the server, run with `sh -c` in `dir`. Empty means Betty can't start the server;
    /// the table then only says how to wait for it.
    #[serde(default)]
    pub start: String,
    /// A command line that stops the server, for servers Betty didn't start or that need a tidy shutdown. Without
    /// one, Betty stops a server it started by signalling its process group.
    #[serde(default)]
    pub stop: String,
    /// The folder the commands run in. `~` stands for the home folder. Default: the home folder.
    #[serde(default)]
    pub dir: String,
    /// How to tell that the server is ready: a path on the server (`/health`, which goes to the server's own address
    /// rather than under `base_url`), a path under `base_url` (`models`), a full URL, or `tcp` for just opening a
    /// connection. Ready means an HTTP 2xx answer. Default: `GET {base_url}/models` for the OpenAI APIs, a
    /// connection for the Anthropic Messages API.
    #[serde(default)]
    pub health: String,
    /// Seconds to wait for the server to become ready after starting it. Loading a big model can take minutes.
    #[serde(default = "default_start_timeout")]
    pub start_timeout: u64,
    /// Start the server at the start of a session when it isn't answering. Off by default: Betty only starts it when
    /// asked (`betty server start`, `/server start`).
    #[serde(default)]
    pub auto_start: bool,
    /// Restart a server Betty started if it exits during a session.
    #[serde(default = "yes")]
    pub restart: bool,
    /// Leave a server Betty started running when Betty exits, instead of stopping it at the end of the session.
    #[serde(default)]
    pub keep_running: bool,
    /// Seconds to hold a request while a server Betty didn't start comes back.
    #[serde(default = "default_hold")]
    pub hold: u64,
    /// Seconds between asking a server to stop (SIGTERM, or the `stop` command) and killing it (SIGKILL).
    #[serde(default = "default_stop_grace")]
    pub stop_grace: u64,
    /// Where the server's output goes. `~` stands for the home folder; a relative path is taken from `dir`. Default:
    /// `$XDG_STATE_HOME/betty/servers/<profile>.log` (usually `~/.local/state/betty/servers/`).
    #[serde(default)]
    pub log: String,
    /// Environment variables set for the commands, on top of Betty's own environment.
    #[serde(default)]
    pub env: BTreeMap<String, String>,
}

fn yes() -> bool {
    true
}
fn default_start_timeout() -> u64 {
    300
}
fn default_hold() -> u64 {
    60
}
fn default_stop_grace() -> u64 {
    10
}

/// The table a profile without one could have written: no commands, and the usual patience.
impl Default for ServerConfig {
    fn default() -> Self {
        ServerConfig {
            start: String::new(),
            stop: String::new(),
            dir: String::new(),
            health: String::new(),
            start_timeout: default_start_timeout(),
            auto_start: false,
            restart: true,
            keep_running: false,
            hold: default_hold(),
            stop_grace: default_stop_grace(),
            log: String::new(),
            env: BTreeMap::new(),
        }
    }
}

impl ServerConfig {
    /// Whether the settings make sense together; the error says which doesn't and why.
    pub(crate) fn check(&self) -> Result<(), String> {
        if self.start_timeout == 0 {
            return Err("[server] start_timeout must be at least 1 second".into());
        }
        if self.auto_start && self.start.trim().is_empty() {
            return Err("[server] auto_start is on, but there is no start command to run".into());
        }
        let h = self.health.trim();
        if h.contains(char::is_whitespace) {
            return Err(format!(
                "[server] health {h:?} has a space in it; give a path, a URL or \"tcp\""
            ));
        }
        Ok(())
    }
}

/// How often to look at the server while waiting for it, and how often to say that the wait goes on.
const POLL: Duration = Duration::from_millis(250);
const PROGRESS_EVERY: Duration = Duration::from_secs(15);
/// A server handed to a service this short a time ago is still starting (milliseconds).
const JUST_NOW_MS: u64 = 60_000;
/// How long one look at the server may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a `stop` command may run before it is stopped itself.
const STOP_COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// A log file larger than this is moved aside (to `.log.1`) when the server is started again.
const LOG_ROTATE_BYTES: u64 = 10 * 1024 * 1024;
/// How much of the log's end to show when the server fails to start.
const LOG_TAIL_LINES: usize = 15;
const LOG_TAIL_BYTES: u64 = 4096;

/// How to tell that the server is ready.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Health {
    /// An HTTP GET that should answer 2xx. `auth` says whether the profile's key may go with it (only when the URL is
    /// on the same server as `base_url`).
    Get { url: String, auth: bool },
    /// Opening a TCP connection to `host:port`.
    Tcp(String),
}

/// A server process Betty started.
struct Proc {
    child: tokio::process::Child,
    /// The process group's id, which is the shell's process id (it was started as the leader of a new group).
    pgid: u32,
    started: Instant,
    /// How it ended, once it has been reaped.
    exit: Option<std::process::ExitStatus>,
    /// It is left running when this session ends: the profile says `keep_running`, or it takes the place of one that
    /// was to outlive its session.
    keep: bool,
    /// The record of this process for other runs of Betty (see [`ServerKeeper::record_path`]).
    record: PathBuf,
}

/// What the record beside the log says of the server Betty started, in this run or another.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Record {
    /// Nothing: Betty hasn't started it.
    Nothing,
    /// It runs, as this process.
    Running(u32),
    /// Its process has gone, and nobody asked it to stop. `keep`: it was to outlive the session that started it.
    Gone { keep: bool },
    /// Betty's start command handed it to something else (`systemctl start`, `docker start`) at this time (see
    /// [`now_ms`]). Whether it still runs can only be told by asking it.
    Handed(u64),
    /// A person stopped it, at this time.
    Stopped(u64),
}

impl Record {
    /// Betty started the server, and as far as the record goes it should be running.
    fn started(self) -> bool {
        matches!(self, Record::Running(_) | Record::Handed(_))
    }
}

#[derive(Default)]
struct State {
    proc: Option<Proc>,
    /// How Betty's server process last ended, for messages and `status`.
    last_exit: Option<String>,
    /// It ended with status 0, which for a start command that hands the server to a service manager (`systemctl
    /// start ...`) is how starting succeeds.
    last_exit_ok: bool,
    /// Betty's server exited by itself (it wasn't stopped), and nobody has dealt with that yet.
    crashed: bool,
    /// A stop is under way, so the process ending is expected rather than a crash.
    stopping: bool,
    /// The person stopped the server (`stop`), so a request that finds it gone shouldn't wait for it to come back.
    stopped: bool,
    /// When the server last answered in this session (see [`now_ms`]; 0: never), and whether its record said then that
    /// Betty had started it. If it has gone since, it crashed, whichever run of Betty started it.
    seen_at: u64,
    seen_ours: bool,
}

/// Looks after the model server for one profile. Made by [`crate::Client::new`] when the profile has an allowed
/// `[server]` table; see the module's documentation.
pub struct ServerKeeper {
    config: ServerConfig,
    /// The profile's name, for messages.
    label: String,
    health: Health,
    http: reqwest::Client,
    /// The profile's authentication headers, sent with a health check on the same server.
    auth_headers: Vec<(String, String)>,
    dir: PathBuf,
    log: PathBuf,
    state: Mutex<State>,
    /// Held while starting, stopping or recovering, so two callers never start two servers.
    op: tokio::sync::Mutex<()>,
    /// When this keeper was made (see [`now_ms`]): a server stopped before that was stopped before this session.
    made: u64,
    /// The person was told that the server is being started or waited for, so they are told when it is ready.
    told: AtomicBool,
    notices: RwLock<Option<Notify>>,
}

/// Written by hand so the authentication headers never show up in a debug print.
impl fmt::Debug for ServerKeeper {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerKeeper")
            .field("label", &self.label)
            .field("config", &self.config)
            .field("health", &self.health)
            .field("log", &self.log)
            .finish_non_exhaustive()
    }
}

/// What [`ServerKeeper::status`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ServerStatus {
    /// The server passed its health check just now.
    pub answering: bool,
    /// The process id of a server that an earlier run of Betty started and left running (`betty server start`, or
    /// `keep_running`), which `stop` can still stop.
    pub left_running: Option<u32>,
    /// The process id of the server Betty started, while it runs.
    pub pid: Option<u32>,
    /// How long Betty's server has been running.
    pub running_for: Option<Duration>,
    /// How Betty's server last ended, if it did.
    pub last_exit: Option<String>,
    /// A person stopped it, and nobody has started it since.
    pub stopped: bool,
    /// The profile has a start command.
    pub can_start: bool,
    /// It can be stopped: the profile has a stop command, or Betty started it.
    pub can_stop: bool,
    /// The server will be left running when Betty exits.
    pub keep_running: bool,
    pub log: PathBuf,
}

impl fmt::Display for ServerStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let answering = if self.answering { "answering" } else { "not answering" };
        match (self.pid, self.running_for) {
            (Some(pid), Some(t)) => write!(
                f,
                "The model server is {answering}. Betty started it (process {pid}, running for {}){}.",
                human_duration(t),
                if self.keep_running {
                    " and will leave it running when it exits"
                } else {
                    " and will stop it at the end of the session"
                }
            )?,
            _ if self.left_running.is_some() => write!(
                f,
                "The model server is {answering}. An earlier run of Betty started it (process {}) and left it \
                 running; stopping it from here works.",
                self.left_running.unwrap_or_default()
            )?,
            _ => {
                write!(f, "The model server is {answering}, and Betty isn't running it.")?;
                if let Some(how) = &self.last_exit {
                    write!(f, " The server Betty last started {how}.")?;
                }
                if !self.answering && self.can_start {
                    write!(f, " It can be started with the profile's start command.")?;
                }
            }
        }
        write!(f, " Its log is {}.", self.log.display())
    }
}

/// What came of a request's wait for the server (see [`ServerKeeper::recover`]).
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Recovery {
    /// The server answers again, so the request can be sent again.
    Back,
    /// There was nothing to wait for. The sentence (which may be empty) says what the person can do, and goes with
    /// the request's error if the client's own retries fail too.
    Nothing(String),
}

impl ServerKeeper {
    /// A keeper for `profile`'s server, or `None` when the profile has no `[server]` table or its table isn't allowed
    /// to run (see [`Profile::server_allowed`]). `http` is the client's own HTTP client; `auth_headers` are the
    /// headers that authenticate a request to the server.
    pub(crate) fn new(
        profile: &Profile,
        http: reqwest::Client,
        auth_headers: Vec<(String, String)>,
    ) -> Option<ServerKeeper> {
        let config = profile.server.clone()?;
        if !profile.server_allowed {
            return None;
        }
        let health = health_target(&config.health, profile.api, &profile.base_url);
        let dir = if config.dir.trim().is_empty() {
            home().unwrap_or_else(|| PathBuf::from("/"))
        } else {
            expand_home(config.dir.trim())
        };
        let log = if config.log.trim().is_empty() {
            state_dir()
                .unwrap_or_else(std::env::temp_dir)
                .join("betty")
                .join("servers")
                .join(format!("{}.log", log_name(profile)))
        } else {
            let p = expand_home(config.log.trim());
            if p.is_absolute() { p } else { dir.join(p) }
        };
        Some(ServerKeeper {
            config,
            label: profile.name.clone(),
            health,
            http,
            auth_headers,
            dir,
            log,
            state: Mutex::new(State::default()),
            op: tokio::sync::Mutex::new(()),
            made: now_ms(),
            told: AtomicBool::new(false),
            notices: RwLock::new(None),
        })
    }

    /// The profile's `[server]` table.
    pub fn config(&self) -> &ServerConfig {
        &self.config
    }

    /// Where the server's output goes when Betty starts it.
    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// Where the keeper's messages go. Without this they are dropped.
    pub fn set_notices(&self, notify: Notify) {
        if let Ok(mut n) = self.notices.write() {
            *n = Some(notify);
        }
    }

    fn notice(&self, state: ServerState, message: String) {
        self.told.store(state != ServerState::Ready, Ordering::Relaxed);
        let notify = self.notices.read().ok().and_then(|n| n.clone());
        if let Some(notify) = notify {
            notify(state, message);
        }
    }

    /// The server answered a request, so if it later stops answering it has gone away.
    pub(crate) fn mark_seen(&self) {
        let ours = self.record().started();
        let mut st = self.lock_state();
        st.seen_at = now_ms();
        st.seen_ours = ours;
        // Answering again (started by hand, say) ends a stop the person asked for.
        st.stopped = false;
    }

    /// The server answers after a wait the person was told about.
    fn say_ready(&self, waited: Duration) {
        if self.told.load(Ordering::Relaxed) {
            self.notice(
                ServerState::Ready,
                if waited >= Duration::from_secs(1) {
                    format!("The model server is ready (after {}).", human_duration(waited))
                } else {
                    "The model server is ready.".into()
                },
            );
        }
    }

    /// Whether a server Betty started is running now.
    pub fn started_by_betty(&self) -> bool {
        let mut st = self.lock_state();
        reap(&mut st);
        st.proc.is_some()
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, State> {
        // A panic while holding this lock can only come from a bug; the state itself is still usable.
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the server passes its health check right now.
    pub async fn healthy(&self) -> bool {
        let ok = match &self.health {
            Health::Tcp(addr) => matches!(
                tokio::time::timeout(PROBE_TIMEOUT, tokio::net::TcpStream::connect(addr.as_str())).await,
                Ok(Ok(_))
            ),
            Health::Get { url, auth } => {
                let mut rb = self.http.get(url).timeout(PROBE_TIMEOUT);
                if *auth {
                    for (k, v) in &self.auth_headers {
                        rb = rb.header(k, v);
                    }
                }
                match rb.send().await {
                    Ok(resp) if resp.status().is_success() => !says_loading(resp).await,
                    _ => false,
                }
            }
        };
        if ok {
            self.mark_seen();
        }
        ok
    }

    /// Whether anything is there at the server's address, also one that is still loading or on its way out. Unlike
    /// [`healthy`](Self::healthy), this doesn't count as the server being seen at work.
    async fn still_there(&self) -> bool {
        match &self.health {
            Health::Tcp(addr) => {
                let connect = tokio::net::TcpStream::connect(addr.as_str());
                matches!(tokio::time::timeout(PROBE_TIMEOUT, connect).await, Ok(Ok(_)))
            }
            // Something that takes the connection and then doesn't answer is there too. A proxy in front of it says
            // 502 or 504 once it is gone.
            Health::Get { url, .. } => match self.http.get(url).timeout(PROBE_TIMEOUT).send().await {
                Ok(resp) => !matches!(resp.status().as_u16(), 502 | 504),
                Err(e) => !e.is_connect(),
            },
        }
    }

    /// What the server is doing now.
    pub async fn status(&self) -> ServerStatus {
        let answering = self.healthy().await;
        let record = self.record();
        let mut st = self.lock_state();
        reap(&mut st);
        let left_running = match record {
            Record::Running(pid) if st.proc.is_none() => Some(pid),
            _ => None,
        };
        ServerStatus {
            answering,
            left_running,
            pid: st.proc.as_ref().map(|p| p.pgid),
            running_for: st.proc.as_ref().map(|p| p.started.elapsed()),
            last_exit: st.last_exit.clone(),
            stopped: !answering && (st.stopped || matches!(record, Record::Stopped(_))),
            can_start: !self.config.start.trim().is_empty(),
            can_stop: !self.config.stop.trim().is_empty() || st.proc.is_some() || left_running.is_some(),
            keep_running: st.proc.as_ref().map_or(self.config.keep_running, |p| p.keep),
            log: self.log.clone(),
        }
    }

    /// At the start of a session: start the server if the profile says `auto_start` and it isn't answering.
    /// Without `auto_start` this does nothing.
    pub async fn start_if_auto(&self) -> Result<(), String> {
        if self.config.auto_start {
            self.ensure_running().await
        } else {
            Ok(())
        }
    }

    /// Make sure the server is answering: if it isn't, start it (when the profile has a start command) and wait until
    /// it answers, saying how the wait goes through the notices. Fails when it can't be started, exits while starting,
    /// or doesn't answer within `start_timeout`.
    pub async fn ensure_running(&self) -> Result<(), String> {
        let _op = self.op.lock().await;
        if self.healthy().await {
            return Ok(());
        }
        let ours_alive = {
            let mut st = self.lock_state();
            reap(&mut st);
            st.crashed = false;
            st.proc.is_some()
        };
        if ours_alive {
            return self.wait_ready(self.start_timeout(), false, true).await;
        }
        if self.config.start.trim().is_empty() && !matches!(self.record(), Record::Running(_)) {
            return Err(format!(
                "The model server for {} isn't answering, and its profile has no start command, so it has to be \
                 started by hand.",
                self.label
            ));
        }
        self.start_and_wait(self.config.keep_running).await
    }

    /// Stop the server if it runs, and start it again: for one that is there but doesn't answer any more.
    pub async fn restart(&self) -> Result<(), String> {
        if self.started_by_betty() || matches!(self.record(), Record::Running(_)) || self.healthy().await {
            self.stop_it(false).await?;
        }
        self.ensure_running().await
    }

    fn start_timeout(&self) -> Duration {
        Duration::from_secs(self.config.start_timeout)
    }

    /// Start the server and wait until it is ready. When another run of Betty has started it in the meantime (or some
    /// time ago, and it is still loading), wait for that one: a second server would only fight it for the port and the
    /// memory. The caller holds `op`.
    async fn start_and_wait(&self, keep: bool) -> Result<(), String> {
        let theirs = {
            let _one_at_a_time = self.lock_starts();
            let seen_at = self.lock_state().seen_at;
            match self.record() {
                Record::Running(_) => true,
                // Handed over since it last answered here, or (never seen here) a moment ago.
                Record::Handed(at) if at > seen_at && (seen_at > 0 || now_ms().saturating_sub(at) < JUST_NOW_MS) => {
                    true
                }
                _ => {
                    self.spawn(keep)?;
                    false
                }
            }
        };
        if theirs {
            self.notice(
                ServerState::Waiting,
                "The model server has been started already; waiting for it to be ready.".into(),
            );
        }
        let went = self.wait_ready(self.start_timeout(), theirs, !theirs).await;
        if went.is_err() && matches!(self.record(), Record::Handed(_)) {
            // Whatever it was handed to didn't bring it up, so the next try starts it afresh.
            let _ = std::fs::remove_file(self.record_path());
        }
        went
    }

    /// Hold the lock that keeps two runs of Betty from starting the same server at the same moment. Without it (the
    /// folder can't be written to, or this isn't Unix) starting goes on as it would with one run.
    #[cfg(unix)]
    fn lock_starts(&self) -> Option<nix::fcntl::Flock<std::fs::File>> {
        let mut path = self.log.clone().into_os_string();
        path.push(".lock");
        std::fs::create_dir_all(self.log.parent()?).ok()?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .ok()?;
        nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusive).ok()
    }
    #[cfg(not(unix))]
    fn lock_starts(&self) {}

    /// Let go of the server Betty started, leaving it running when the keeper is dropped: for `betty server start`,
    /// whose server should outlive the command. Its record stays, so a later `betty server stop` (or `/server stop`
    /// in a session) can still stop it. Does nothing when Betty isn't running a server.
    pub fn release(&self) {
        let mut st = self.lock_state();
        reap(&mut st);
        // Dropping the child neither kills nor waits for it (it wasn't started with `kill_on_drop`); the runtime
        // reaps it if it exits while Betty still runs.
        if let Some(p) = st.proc.take() {
            write_record(&p.record, p.pgid, true);
        }
    }

    /// Where the record of the server Betty started is kept: next to its log, with `.pid` added. It holds the process
    /// id and the time the process started (as the kernel counts it), so that another run of Betty can tell the very
    /// same process from a new one that happens to have been given the same id; then `session` when the server ends
    /// with the session that started it. For a server a person stopped, it holds `stopped` and when; for one that the
    /// start command handed to a service, `handed` and when.
    fn record_path(&self) -> PathBuf {
        let mut p = self.log.clone().into_os_string();
        p.push(".pid");
        PathBuf::from(p)
    }

    /// What the record says now. It names a running server when the process is still there, still leads its own process
    /// group and started at the recorded time. Only on Linux, where that can be checked; elsewhere a server left
    /// running needs a `stop` command.
    fn record(&self) -> Record {
        let text = std::fs::read_to_string(self.record_path()).unwrap_or_default();
        let words: Vec<&str> = text.split_whitespace().collect();
        let number = |at: usize| words.get(at).and_then(|w| w.parse::<u64>().ok());
        match words.first() {
            Some(&"stopped") => return number(1).map_or(Record::Nothing, Record::Stopped),
            Some(&"handed") => return number(1).map_or(Record::Nothing, Record::Handed),
            _ => {}
        }
        let (Some(pid), Some(start)) = (number(0).and_then(|n| u32::try_from(n).ok()), number(1)) else {
            return Record::Nothing;
        };
        if !cfg!(target_os = "linux") {
            return Record::Nothing;
        }
        if pid > 1 && proc_start(pid) == Some(start) && proc_group(pid) == Some(pid) {
            Record::Running(pid)
        } else {
            Record::Gone {
                keep: words.get(2) != Some(&"session"),
            }
        }
    }

    /// [`ServerKeeper::record`], looking twice before believing that the process has gone: when a start command hands
    /// the server to a service and exits, it takes the run of Betty that started it a moment to write that down.
    async fn settled_record(&self) -> Record {
        let record = self.record();
        if !matches!(record, Record::Gone { .. }) {
            return record;
        }
        tokio::time::sleep(POLL * 3).await;
        self.record()
    }

    /// Whether a person stopped the server while this session was going, and nobody has started it since.
    fn stopped_on_purpose(&self) -> bool {
        let st = self.lock_state();
        st.stopped || matches!(self.record(), Record::Stopped(at) if at > st.seen_at.max(self.made))
    }

    /// Stop a server an earlier run of Betty left running: SIGTERM to its group, SIGKILL after the grace period.
    async fn stop_left_running(&self, pid: u32, start: Option<u64>, grace: Duration) -> Result<String, String> {
        let gone = |pid| proc_start(pid) != start;
        let wait = |limit: Duration| async move {
            let deadline = Instant::now() + limit;
            while !gone(pid) {
                if Instant::now() >= deadline {
                    return false;
                }
                tokio::time::sleep(POLL).await;
            }
            true
        };
        if wait(Duration::ZERO).await {
            return Ok("it had already stopped".into());
        }
        kill_group(pid, Signal::Term);
        if wait(grace).await {
            return Ok("asked it to stop".into());
        }
        // Checked again just before killing, so a process that took the id in between is never hit.
        if !gone(pid) && proc_group(pid) == Some(pid) {
            kill_group(pid, Signal::Kill);
        }
        if wait(Duration::from_secs(5)).await {
            Ok(format!(
                "killed it, because it was still running {} seconds after being asked to stop",
                grace.as_secs()
            ))
        } else {
            Err(
                "The model server didn't stop even after it was killed; it may be stuck in the kernel (for example \
                 waiting on a GPU driver)."
                    .into(),
            )
        }
    }

    /// At the end of a session: stop the server if Betty started it and the profile doesn't say `keep_running`.
    /// Returns what happened, or `None` when there was nothing to stop.
    pub async fn shutdown(&self) -> Option<Result<String, String>> {
        let ends = {
            let mut st = self.lock_state();
            reap(&mut st);
            st.proc.as_ref().is_some_and(|p| !p.keep)
        };
        if !ends {
            return None;
        }
        // Its record stays: another session that is using this server finds its process gone, and starts it again.
        Some(self.stop_it(false).await)
    }

    /// Stop the server. With a `stop` command, that command is run (whoever started the server). A server Betty
    /// started, in this run or an earlier one, is then asked to stop with SIGTERM to its process group if it is still
    /// running, and killed with SIGKILL after `stop_grace` seconds. Returns a sentence saying what was done.
    ///
    /// The record says that a person stopped it, so that no session using it starts it again by itself.
    pub async fn stop(&self) -> Result<String, String> {
        self.stop_it(true).await
    }

    /// [`ServerKeeper::stop`]; without `on_purpose`, sessions that use the server take its end for a crash, and start it
    /// again.
    async fn stop_it(&self, on_purpose: bool) -> Result<String, String> {
        let _op = self.op.lock().await;
        let ours = {
            let mut st = self.lock_state();
            reap(&mut st);
            st.crashed = false;
            if st.proc.is_some() {
                st.stopping = true;
            }
            st.proc.is_some()
        };
        let earlier = match self.record() {
            Record::Running(pid) if !ours => Some(pid),
            _ => None,
        };
        let earlier_start = earlier.and_then(proc_start);
        let has_command = !self.config.stop.trim().is_empty();
        if !ours && earlier.is_none() && !has_command {
            return Err(
                "Betty didn't start this model server and its profile has no stop command, so it was left running."
                    .into(),
            );
        }
        let grace = Duration::from_secs(self.config.stop_grace);
        let mut done = Vec::new();
        // Said before it is done, so that a session whose request is cut off by this doesn't take it for a crash.
        let record = self.record_path();
        let before = std::fs::read(&record);
        let say_stopped = || {
            if on_purpose && record.parent().is_some_and(Path::is_dir) {
                let _ = std::fs::write(&record, format!("stopped {}\n", now_ms()));
            }
        };
        let take_back = || {
            if let (true, Ok(text)) = (on_purpose, &before) {
                let _ = std::fs::write(&record, text);
            }
        };
        say_stopped();
        if has_command {
            if let Err(e) = self.run_stop_command().await {
                self.finish_stop();
                take_back();
                return Err(e);
            }
            done.push("ran the profile's stop command".to_string());
        }
        let outcome = if ours {
            if has_command && self.wait_exit(grace).await {
                Ok(())
            } else {
                self.signal_group(Signal::Term);
                if self.wait_exit(grace).await {
                    done.push("asked it to stop".into());
                    Ok(())
                } else {
                    self.signal_group(Signal::Kill);
                    if self.wait_exit(Duration::from_secs(5)).await {
                        done.push(format!(
                            "killed it, because it was still running {} seconds after being asked to stop",
                            grace.as_secs()
                        ));
                        Ok(())
                    } else {
                        Err(
                            "The model server didn't stop even after it was killed; it may be stuck in the kernel \
                             (for example waiting on a GPU driver)."
                                .to_string(),
                        )
                    }
                }
            }
        } else if let Some(pid) = earlier {
            let limit = if has_command { grace } else { Duration::ZERO };
            let deadline = Instant::now() + limit;
            while proc_start(pid) == earlier_start && Instant::now() < deadline {
                tokio::time::sleep(POLL).await;
            }
            if proc_start(pid) == earlier_start {
                self.stop_left_running(pid, earlier_start, grace)
                    .await
                    .map(|how| done.push(how))
            } else {
                Ok(())
            }
        } else {
            // Nothing here says which process it is, only whether it still answers. A stop command that merely asks
            // it to end returns before it has: starting it again now would find the old one and take it for ready.
            let deadline = Instant::now() + grace;
            let mut there = self.still_there().await;
            while there && Instant::now() < deadline {
                tokio::time::sleep(POLL).await;
                there = self.still_there().await;
            }
            if there {
                done.push(format!(
                    "but something still answers at its address after {} seconds",
                    grace.as_secs()
                ));
            }
            Ok(())
        };
        self.finish_stop();
        match &outcome {
            Ok(()) => {
                // Again, now that it is done: requests it still answered came before this.
                say_stopped();
                self.lock_state().stopped |= on_purpose;
            }
            Err(_) => take_back(),
        }
        outcome.map(|()| format!("Stopped the model server ({}).", done.join(", ")))
    }

    fn finish_stop(&self) {
        let mut st = self.lock_state();
        reap(&mut st);
        st.stopping = false;
        st.crashed = false;
    }

    /// Run the profile's stop command, with its output going to the log, and give up on it after a minute.
    async fn run_stop_command(&self) -> Result<(), String> {
        let (out, err) = self.open_log("stop", &self.config.stop)?;
        let mut cmd = self.command(&self.config.stop);
        cmd.stdout(out).stderr(err).kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("The profile's stop command couldn't be started: {e}."))?;
        let pgid = child.id();
        match tokio::time::timeout(STOP_COMMAND_TIMEOUT, child.wait()).await {
            Ok(Ok(status)) if status.success() => Ok(()),
            Ok(Ok(status)) => Err(format!(
                "The profile's stop command failed ({}); its output is in {}.",
                describe_exit(status),
                self.log.display()
            )),
            Ok(Err(e)) => Err(format!("Couldn't wait for the profile's stop command: {e}.")),
            Err(_) => {
                // The shell hasn't been reaped (the wait timed out), so its group id is still its own.
                if let Some(pgid) = pgid {
                    kill_group(pgid, Signal::Kill);
                }
                let _ = child.wait().await;
                Err(format!(
                    "The profile's stop command was still running after {} seconds, so it was stopped.",
                    STOP_COMMAND_TIMEOUT.as_secs()
                ))
            }
        }
    }

    /// Send a signal to the process group of Betty's server, if it is still there.
    fn signal_group(&self, sig: Signal) {
        let mut st = self.lock_state();
        if let Some(p) = st.proc.as_mut() {
            // Only signalled while the leader hasn't been reaped, so the group id can't belong to anyone else.
            if !leader_reaped(p) {
                kill_group(p.pgid, sig);
            }
        }
    }

    /// Wait up to `limit` for Betty's server to exit. True when it has (or there was none).
    async fn wait_exit(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            {
                let mut st = self.lock_state();
                reap(&mut st);
                if st.proc.is_none() {
                    return true;
                }
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Whether a request that couldn't reach the server should wait for it: Betty's server has exited, or the server
    /// doesn't pass its health check.
    pub(crate) async fn looks_down(&self) -> bool {
        let crashed = {
            let mut st = self.lock_state();
            reap(&mut st);
            st.crashed
        };
        crashed || !self.healthy().await
    }

    /// Bring the server back for a request that couldn't reach it (or, with `answered`, that the server turned away
    /// with "503 not ready"), or say why it can't be. [`Recovery::Back`] comes once the server answers its health
    /// check again; [`Recovery::Nothing`] means there was nothing to wait for, so the client's usual retries go on.
    pub(crate) async fn recover(&self, answered: bool) -> Result<Recovery, String> {
        let _op = self.op.lock().await;
        let (crashed, ours_alive, last_exit, seen, seen_ours) = {
            let mut st = self.lock_state();
            reap(&mut st);
            (
                st.crashed,
                st.proc.is_some(),
                st.last_exit.clone(),
                st.seen_at > 0,
                st.seen_ours,
            )
        };
        if !crashed && self.healthy().await {
            // Someone else (another request, or a person) has brought it back already.
            return Ok(Recovery::Back);
        }
        let was_stopped = || {
            // The person stopped it on purpose; waiting for it, or starting it again unasked, would undo that.
            Ok(Recovery::Nothing(format!(
                "The model server was stopped.{}",
                self.start_hint()
            )))
        };
        if !answered && self.stopped_on_purpose() {
            return was_stopped();
        }
        let record = if crashed {
            // Known first hand.
            self.record()
        } else {
            self.settled_record().await
        };
        let gone = match record {
            _ if ours_alive || !seen_ours => None,
            Record::Gone { keep } => Some(keep),
            Record::Handed(_) if !answered => Some(true),
            _ => None,
        };
        if crashed || gone.is_some() {
            let how = last_exit.filter(|_| crashed).unwrap_or_else(|| {
                if matches!(record, Record::Handed(_)) {
                    "it doesn't answer any more".into()
                } else {
                    "its process has gone".into()
                }
            });
            if !self.config.restart {
                return Err(format!(
                    "The model server stopped ({how}), and its profile says not to restart it (restart = false). Its \
                     log is {}.",
                    self.log.display()
                ));
            }
            self.notice(
                ServerState::Starting,
                format!("The model server stopped ({how}); restarting it."),
            );
            self.lock_state().crashed = false;
            let keep = self.config.keep_running || gone == Some(true);
            return self.start_and_wait(keep).await.map(|()| Recovery::Back);
        }
        let theirs = !ours_alive && (matches!(record, Record::Running(_)) || (answered && record.started()));
        if ours_alive || theirs {
            // Betty's server is running but not answering: still loading, or busy with something long.
            self.notice(
                ServerState::Waiting,
                "The model server isn't ready; waiting for it.".into(),
            );
            return self
                .wait_ready(self.start_timeout(), theirs, false)
                .await
                .map(|()| Recovery::Back);
        }
        let hold = Duration::from_secs(self.config.hold);
        if answered {
            // Someone else's server is up but not ready, most likely still loading its model. Starting another one
            // would only fight it for the port, so the only thing to do is wait.
            if hold.is_zero() {
                return Ok(Recovery::Nothing(String::new()));
            }
            self.notice(
                ServerState::Waiting,
                format!(
                    "The model server isn't ready yet (it may still be loading its model); waiting up to {}.",
                    human_duration(hold)
                ),
            );
            let started = Instant::now();
            if self.wait_healthy(hold).await {
                self.say_ready(started.elapsed());
                return Ok(Recovery::Back);
            }
            return Err(format!(
                "The model server still wasn't ready after {} (the profile's [server] hold). If it takes longer to \
                 load its model, raise hold.",
                human_duration(hold)
            ));
        }
        let auto = self.config.auto_start && !self.config.start.trim().is_empty();
        if seen && !hold.is_zero() {
            self.notice(
                ServerState::Waiting,
                format!(
                    "The model server stopped answering; waiting up to {} for it to come back.",
                    human_duration(hold)
                ),
            );
            let deadline = Instant::now() + hold;
            loop {
                if self.healthy().await {
                    self.notice(ServerState::Ready, "The model server is back.".into());
                    return Ok(Recovery::Back);
                }
                if self.record() != record && self.record().started() {
                    // Another run of Betty is starting it (`betty server start`, or an app's Start button). Loading
                    // may well take longer than `hold`.
                    return self
                        .start_and_wait(self.config.keep_running)
                        .await
                        .map(|()| Recovery::Back);
                }
                if self.stopped_on_purpose() {
                    return was_stopped();
                }
                if Instant::now() >= deadline {
                    break;
                }
                tokio::time::sleep(POLL).await;
            }
            if !auto {
                return Err(format!(
                    "The model server didn't come back within {}.{}",
                    human_duration(hold),
                    self.start_hint()
                ));
            }
        } else if !auto {
            // Nobody has started it (or it went away and the profile says not to wait). That may be a moment's
            // network trouble, so the client's own retries still run; the sentence goes with their final error.
            return Ok(Recovery::Nothing(format!(
                "The model server isn't running.{}",
                self.start_hint()
            )));
        }
        self.notice(ServerState::Starting, "Starting the model server.".into());
        self.start_and_wait(self.config.keep_running)
            .await
            .map(|()| Recovery::Back)
    }

    fn start_hint(&self) -> String {
        if self.config.start.trim().is_empty() {
            " Start it by hand, then try again.".into()
        } else {
            " Start it with `betty server start` (or /server start in a session), then try again.".into()
        }
    }

    /// Poll the health check until it passes or `limit` runs out, without regard to any process.
    async fn wait_healthy(&self, limit: Duration) -> bool {
        let deadline = Instant::now() + limit;
        loop {
            if self.healthy().await {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// Wait for the server to answer its health check, watching Betty's own process if there is one, or (`theirs`) the
    /// one another run of Betty started: if it exits meanwhile, fail at once with the end of its log. When the time runs out and `stop_on_timeout` is set, the
    /// process Betty just started is stopped, because a server that never became ready is only holding memory.
    async fn wait_ready(&self, limit: Duration, theirs: bool, stop_on_timeout: bool) -> Result<(), String> {
        let started = Instant::now();
        let mut next_progress = started + PROGRESS_EVERY;
        loop {
            if self.healthy().await {
                self.say_ready(started.elapsed());
                return Ok(());
            }
            if theirs {
                match self.settled_record().await {
                    Record::Gone { .. } => {
                        return Err(format!(
                            "The model server stopped before it was ready.{}",
                            self.log_tail_note()
                        ));
                    }
                    Record::Stopped(_) => return Err("The model server was stopped before it was ready.".into()),
                    Record::Running(_) | Record::Handed(_) | Record::Nothing => {}
                }
            }
            {
                let mut st = self.lock_state();
                let had = st.proc.is_some();
                reap(&mut st);
                if had && st.proc.is_none() {
                    // It exited while starting: that is a failure to start, not a crash to restart from.
                    st.crashed = false;
                    if st.last_exit_ok {
                        // Status 0: a start command that hands the server to something else (`systemctl start`,
                        // `docker start`) has done its job. Keep waiting for the server, which is now not Betty's
                        // to restart or to stop without a stop command.
                        drop(st);
                        self.notice(
                            ServerState::Waiting,
                            "The start command finished; waiting for the server it started to answer.".into(),
                        );
                    } else {
                        let how = st.last_exit.clone().unwrap_or_else(|| "exited".into());
                        drop(st);
                        return Err(format!(
                            "The model server {how} before it was ready.{}",
                            self.log_tail_note()
                        ));
                    }
                }
            }
            let now = Instant::now();
            if now.duration_since(started) >= limit {
                if stop_on_timeout && self.started_by_betty() {
                    {
                        self.lock_state().stopping = true;
                    }
                    self.signal_group(Signal::Term);
                    if !self.wait_exit(Duration::from_secs(self.config.stop_grace)).await {
                        self.signal_group(Signal::Kill);
                        self.wait_exit(Duration::from_secs(5)).await;
                    }
                    self.finish_stop();
                    return Err(format!(
                        "The model server didn't answer within {} (the profile's start_timeout), so it was stopped. \
                         If the model just takes longer to load, raise start_timeout.{}",
                        human_duration(limit),
                        self.log_tail_note()
                    ));
                }
                return Err(format!(
                    "The model server didn't answer within {}.{}",
                    human_duration(limit),
                    self.log_tail_note()
                ));
            }
            if now >= next_progress {
                self.notice(
                    ServerState::Waiting,
                    format!(
                        "Still waiting for the model server ({} so far, up to {}).",
                        human_duration(now.duration_since(started)),
                        human_duration(limit)
                    ),
                );
                next_progress = now + PROGRESS_EVERY;
            }
            tokio::time::sleep(POLL).await;
        }
    }

    /// The end of the log, as a few lines to add to an error message.
    fn log_tail_note(&self) -> String {
        match log_tail(&self.log) {
            Some(tail) if !tail.trim().is_empty() => {
                format!(" The end of its log ({}):\n{}", self.log.display(), tail.trim_end())
            }
            _ => format!(" Its log is {}.", self.log.display()),
        }
    }

    /// `sh -c line` in the server's folder with the profile's environment, in a process group of its own.
    fn command(&self, line: &str) -> tokio::process::Command {
        let mut cmd = tokio::process::Command::new("sh");
        cmd.arg("-c")
            .arg(line)
            .current_dir(&self.dir)
            .envs(&self.config.env)
            .stdin(Stdio::null());
        // A group of its own: the person's Ctrl-C (sent to the terminal's group) doesn't reach it, and stopping it
        // can reach every process it starts (vLLM, for one, starts worker processes).
        #[cfg(unix)]
        cmd.process_group(0);
        cmd
    }

    /// Open the log for appending (moving a large one aside first) with a line saying what is being run, and return
    /// it twice, for standard output and standard error.
    fn open_log(&self, what: &str, line: &str) -> Result<(Stdio, Stdio), String> {
        if let Some(parent) = self.log.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                format!(
                    "Couldn't make the folder for the server log, {}: {e}.",
                    parent.display()
                )
            })?;
        }
        if std::fs::metadata(&self.log).is_ok_and(|m| m.len() > LOG_ROTATE_BYTES) {
            let mut old = self.log.clone().into_os_string();
            old.push(".1");
            let _ = std::fs::rename(&self.log, old);
        }
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .map_err(|e| format!("Couldn't open the server log {}: {e}.", self.log.display()))?;
        let (_, stamp) = betty_core::time::utc_now();
        let _ = writeln!(file, "--- {stamp} UTC, {what}: {line}");
        let copy = file
            .try_clone()
            .map_err(|e| format!("Couldn't open the server log {}: {e}.", self.log.display()))?;
        Ok((Stdio::from(file), Stdio::from(copy)))
    }

    /// Start the server; `keep` leaves it running when this session ends. The caller holds `op` and the starting lock.
    fn spawn(&self, keep: bool) -> Result<(), String> {
        let line = self.config.start.trim();
        if line.is_empty() {
            return Err(format!(
                "The profile for {} has no start command, so the model server can't be started.",
                self.label
            ));
        }
        if !self.dir.is_dir() {
            return Err(format!(
                "The model server's folder {} doesn't exist (the profile's [server] dir).",
                self.dir.display()
            ));
        }
        let (out, err) = self.open_log("start", line)?;
        let mut cmd = self.command(line);
        // Not `kill_on_drop`: whether the server outlives the keeper is decided in `Drop` (see there), and
        // `release` lets it go on purpose.
        cmd.stdout(out).stderr(err).kill_on_drop(false);
        let child = cmd
            .spawn()
            .map_err(|e| format!("The model server's start command couldn't be run: {e}."))?;
        let Some(pgid) = child.id() else {
            return Err("The model server exited the moment it was started.".into());
        };
        let record = self.record_path();
        write_record(&record, pgid, keep);
        let mut st = self.lock_state();
        st.proc = Some(Proc {
            child,
            pgid,
            started: Instant::now(),
            exit: None,
            keep,
            record,
        });
        st.crashed = false;
        st.stopping = false;
        st.stopped = false;
        drop(st);
        self.notice(
            ServerState::Starting,
            format!(
                "Started the model server (process {pgid}); its output goes to {}.",
                self.log.display()
            ),
        );
        Ok(())
    }
}

impl Drop for ServerKeeper {
    /// A keeper dropped while its server runs (Betty exiting without calling [`ServerKeeper::shutdown`], or in a
    /// hurry) asks the whole group to stop and kills the group's leader, which is usually the server itself, so a
    /// model doesn't stay in memory with nobody to stop it. With `keep_running`, or after
    /// [`ServerKeeper::release`], the server is left running, and its record lets a later `stop` find it.
    fn drop(&mut self) {
        let st = self.state.get_mut().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = st.proc.as_mut()
            && !p.keep
            && !leader_reaped(p)
        {
            kill_group(p.pgid, Signal::Term);
            let _ = p.child.start_kill();
        }
    }
}

/// Notice that Betty's server has exited, if it has: record how, sweep up anything left in its group, and mark it
/// as crashed unless a stop was under way.
fn reap(st: &mut State) {
    let Some(p) = st.proc.as_mut() else {
        return;
    };
    match leader(p) {
        Leader::Running => return,
        Leader::Exited => {
            // The leader has exited but isn't reaped yet, so its id still names only its own group: anything it
            // left behind (a worker process, say) can be killed without any risk of hitting someone else's process.
            kill_group(p.pgid, Signal::Kill);
            if let Ok(Some(status)) = p.child.try_wait() {
                p.exit = Some(status);
            }
        }
        Leader::Reaped => {}
    }
    let how = p.exit.map(describe_exit).unwrap_or_else(|| "exited".into());
    st.last_exit_ok = p.exit.is_some_and(|e| e.success());
    if st.last_exit_ok {
        // It ended well: it has handed the server to a service, say, and nobody should take that for a crash.
        let _ = std::fs::write(&p.record, format!("handed {}\n", now_ms()));
    }
    st.proc = None;
    st.last_exit = Some(how);
    if !st.stopping {
        st.crashed = true;
    }
}

/// Where the leader of Betty's server group (the shell it was started with) stands.
enum Leader {
    Running,
    /// It has exited, but hasn't been reaped, so its id can't have been given to another process yet.
    Exited,
    /// It has exited and been reaped: its id may now belong to someone else and mustn't be signalled.
    Reaped,
}

fn leader(p: &mut Proc) -> Leader {
    if p.exit.is_some() {
        return Leader::Reaped;
    }
    #[cfg(target_os = "linux")]
    {
        // Look without reaping (WNOWAIT), so that the group can still be signalled safely once the leader is gone.
        use nix::sys::wait::{Id, WaitPidFlag, WaitStatus, waitid};
        let flags = WaitPidFlag::WEXITED | WaitPidFlag::WNOHANG | WaitPidFlag::WNOWAIT;
        let Ok(pid) = i32::try_from(p.pgid) else {
            return Leader::Reaped;
        };
        match waitid(Id::Pid(nix::unistd::Pid::from_raw(pid)), flags) {
            Ok(WaitStatus::StillAlive) => Leader::Running,
            Ok(_) => Leader::Exited,
            // ECHILD: it was reaped already, somehow; don't touch its id.
            Err(_) => {
                p.exit = p.child.try_wait().ok().flatten();
                Leader::Reaped
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // Elsewhere there's no portable way to look without reaping, so look by reaping, and give up the sweep of
        // the group that Linux allows.
        match p.child.try_wait() {
            Ok(None) => Leader::Running,
            Ok(Some(status)) => {
                p.exit = Some(status);
                Leader::Reaped
            }
            Err(_) => Leader::Reaped,
        }
    }
}

/// Whether the leader has been reaped already, after which its group id mustn't be signalled.
fn leader_reaped(p: &mut Proc) -> bool {
    matches!(leader(p), Leader::Reaped)
}

#[derive(Clone, Copy)]
enum Signal {
    Term,
    Kill,
}

fn kill_group(pgid: u32, sig: Signal) {
    #[cfg(unix)]
    {
        use nix::{sys::signal, unistd::Pid};
        let sig = match sig {
            Signal::Term => signal::Signal::SIGTERM,
            Signal::Kill => signal::Signal::SIGKILL,
        };
        if let Ok(id) = i32::try_from(pgid)
            && id > 1
        {
            let _ = signal::killpg(Pid::from_raw(id), sig);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (pgid, sig);
    }
}

/// Record the server Betty just started (see [`ServerKeeper::record_path`]).
fn write_record(path: &Path, pid: u32, keep: bool) {
    if let Some(start) = proc_start(pid) {
        let _ = std::fs::write(path, format!("{pid} {start}{}\n", if keep { "" } else { " session" }));
    }
}

/// Milliseconds since 1970, for telling what happened first across runs of Betty.
fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// The fields of `/proc/<pid>/stat` after the process's name (which is in brackets and may hold spaces), counted
/// from the state, field 3. `None` for a process that doesn't exist or has exited (a zombie), or off Linux.
fn proc_stat(pid: u32) -> Option<Vec<String>> {
    if !cfg!(target_os = "linux") {
        return None;
    }
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    let fields: Vec<String> = stat
        .rsplit_once(')')?
        .1
        .split_whitespace()
        .map(str::to_string)
        .collect();
    (fields.first().is_some_and(|state| state != "Z" && state != "X")).then_some(fields)
}

/// When the process started, in clock ticks since the machine started (field 22 of its stat): with the process id,
/// this names one process for good, because ids are reused but not at the same moment.
fn proc_start(pid: u32) -> Option<u64> {
    proc_stat(pid)?.get(19)?.parse().ok()
}

/// The process group the process is in (field 5 of its stat).
fn proc_group(pid: u32) -> Option<u32> {
    proc_stat(pid)?.get(2)?.parse().ok()
}

fn describe_exit(status: std::process::ExitStatus) -> String {
    if let Some(code) = status.code() {
        return format!("exited with status {code}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            let name = match sig {
                6 => " (SIGABRT)",
                9 => " (SIGKILL, which is also what the kernel uses when memory runs out)",
                11 => " (SIGSEGV, a crash)",
                15 => " (SIGTERM)",
                _ => "",
            };
            return format!("was ended by signal {sig}{name}");
        }
    }
    "exited".into()
}

/// The last few lines of a log file, read from its last few kilobytes.
fn log_tail(path: &Path) -> Option<String> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(LOG_TAIL_BYTES))).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().collect();
    let from = lines.len().saturating_sub(LOG_TAIL_LINES);
    Some(lines[from..].iter().map(|l| format!("  {l}\n")).collect())
}

/// The most of a health check's answer that's read. A longer one (a long list of models) isn't a word on loading.
const HEALTH_BODY: usize = 64 * 1024;

/// Whether a health check that was answered with a 2xx says in so many words that the model is still loading. Some
/// servers listen, and answer, from the moment they start.
async fn says_loading(mut resp: reqwest::Response) -> bool {
    let mut body = Vec::new();
    while let Ok(Some(piece)) = resp.chunk().await {
        body.extend_from_slice(&piece);
        if body.len() > HEALTH_BODY {
            return false;
        }
    }
    still_loading(&body)
}

/// `"loading": true` or `"status": "loading"` at the top of a JSON answer.
fn still_loading(body: &[u8]) -> bool {
    serde_json::from_slice::<serde_json::Value>(body).is_ok_and(|v| {
        v["loading"] == true
            || v["status"]
                .as_str()
                .is_some_and(|s| s.to_ascii_lowercase().starts_with("loading"))
    })
}

/// Where to look to see whether the server is ready; see [`ServerConfig::health`].
fn health_target(health: &str, api: Api, base_url: &str) -> Health {
    let base = base_url.trim().trim_end_matches('/');
    let base_origin = origin(base);
    let h = health.trim();
    if h.eq_ignore_ascii_case("tcp") {
        return Health::Tcp(host_port(base));
    }
    let url = if h.starts_with("http://") || h.starts_with("https://") {
        h.to_string()
    } else if h.starts_with('/') {
        format!("{base_origin}{h}")
    } else if !h.is_empty() {
        format!("{base}/{h}")
    } else {
        match api {
            Api::Chat | Api::Responses => format!("{base}/models"),
            // Local engines that speak Messages don't all serve a models list, so just see that something listens.
            Api::Messages => return Health::Tcp(host_port(base)),
        }
    };
    let auth = origin(&url) == base_origin;
    Health::Get { url, auth }
}

/// `scheme://host:port` of a URL.
fn origin(url: &str) -> String {
    match url.split_once("://") {
        Some((scheme, rest)) => {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            format!("{}://{}", scheme.to_ascii_lowercase(), authority.to_ascii_lowercase())
        }
        None => url.to_string(),
    }
}

/// `host:port` of a URL, with the scheme's usual port when none is written.
fn host_port(url: &str) -> String {
    let (scheme, rest) = url.split_once("://").unwrap_or(("http", url));
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let authority = authority.rsplit_once('@').map(|(_, a)| a).unwrap_or(authority);
    let has_port = match authority.rfind(']') {
        Some(end) => authority[end..].contains(':'),
        None => authority.contains(':'),
    };
    if has_port {
        authority.to_string()
    } else {
        let port = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
        format!("{authority}:{port}")
    }
}

/// The log file's name: the profile file's name, or the profile's name made safe for a file name.
fn log_name(profile: &Profile) -> String {
    let from_file = Path::new(&profile.source)
        .file_stem()
        .filter(|_| profile.source.ends_with(".toml"))
        .map(|s| s.to_string_lossy().into_owned());
    let raw = from_file.unwrap_or_else(|| profile.name.clone());
    let mut name: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-' {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    name = name.trim_matches(['-', '.']).to_string();
    if name.is_empty() { "server".into() } else { name }
}

fn home() -> Option<PathBuf> {
    std::env::var_os("HOME").filter(|h| !h.is_empty()).map(PathBuf::from)
}

fn state_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| home().map(|h| h.join(".local").join("state")))
}

/// `~` and `~/...` with the home folder put in.
pub(crate) fn expand_home(path: &str) -> PathBuf {
    match (path.strip_prefix('~'), home()) {
        (Some(""), Some(h)) => h,
        (Some(rest), Some(h)) if rest.starts_with('/') => h.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(path),
    }
}

fn human_duration(d: Duration) -> String {
    let s = d.as_secs();
    if s == 1 {
        "1 second".into()
    } else if s < 120 {
        format!("{s} seconds")
    } else {
        format!("{} minutes", s / 60)
    }
}

#[cfg(test)]
mod tests {
    //! These tests start a tiny stand-in model server written in Python (`python3` is on every CI runner), so they
    //! need no model and no network. Each one skips, saying why, when `python3` isn't installed.

    use super::*;
    use crate::Client;
    use betty_core::{Message, Model, Request};

    /// A stand-in model server: answers `/health` and `/v1/models`, and a fixed chat completion. Its first argument
    /// is the port; its second, seconds to wait before listening (a slow start); its third, seconds to answer
    /// everything with 503 after it starts listening (a model loading, the way llama.cpp's server does it); its
    /// fourth, seconds for `/health` to answer 200 and say that it's loading (the way others do it). Asked to "crash
    /// once" or to "crash always", it does, partway through its reply.
    const FAKE: &str = r#"
import json, os, sys, time
from http.server import ThreadingHTTPServer, BaseHTTPRequestHandler
port = int(sys.argv[1])
time.sleep(float(sys.argv[2]) if len(sys.argv) > 2 else 0)
loading_until = time.time() + (float(sys.argv[3]) if len(sys.argv) > 3 else 0)
says_loading_until = time.time() + (float(sys.argv[4]) if len(sys.argv) > 4 else 0)
class H(BaseHTTPRequestHandler):
    def log_message(self, *a):
        sys.stderr.write("request %s\n" % self.path)
    def reply(self, code, obj):
        b = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(b)))
        self.end_headers()
        self.wfile.write(b)
    def loading(self):
        if time.time() < loading_until:
            self.reply(503, {"error": {"code": 503, "message": "Loading model"}})
            return True
        return False
    def do_GET(self):
        if self.loading():
            return
        if self.path == "/health" and time.time() < says_loading_until:
            self.reply(200, {"status": "ok", "loaded": False, "loading": True, "percent": 58})
        elif self.path in ("/health", "/v1/models"):
            self.reply(200, {"status": "ok", "data": [{"id": "fake"}]})
        else:
            self.reply(404, {"error": "no such page"})
    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.loading():
            return
        if b"crash always" in body or b"crash once" in body and not os.path.exists("crashed"):
            open("crashed", "w").close()
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream")
            self.end_headers()
            self.wfile.write(b'data: {"choices": [{"index": 0, "delta": {"content": "hel"}}]}\n\n')
            self.wfile.flush()
            os._exit(1)
        self.reply(200, {"choices": [{"index": 0, "message": {"role": "assistant", "content": "hello"},
                         "finish_reason": "stop"}], "usage": {"prompt_tokens": 3, "completion_tokens": 1}})
print("listening on", port, flush=True)
ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
"#;

    fn have_python() -> bool {
        let ok = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success());
        if !ok {
            eprintln!("skipped: python3 isn't installed, and the stand-in model server is a Python script");
        }
        ok
    }

    /// A fresh folder holding the stand-in server's script, and a free port.
    fn setup(name: &str) -> (PathBuf, u16) {
        let dir = std::env::temp_dir().join(format!("betty-server-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("fake.py"), FAKE).unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        (dir, port)
    }

    /// A profile for the stand-in server on `port` with the given `[server]` lines, allowed to run them.
    fn profile(dir: &Path, port: u16, server: &str) -> Profile {
        let text = format!(
            "name = \"fake\"\napi = \"chat\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nretries = 0\n\
             connect_timeout_s = 2\nidle_timeout_s = 20\n[server]\ndir = {:?}\nlog = \"server.log\"\nstop_grace = 3\n\
             {server}",
            dir.display().to_string()
        );
        let mut p = Profile::from_toml(&text, "test").unwrap();
        p.server_allowed = true;
        p
    }

    /// A client whose notices are collected.
    fn client(p: Profile) -> (Client, Arc<Mutex<Vec<String>>>) {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = seen.clone();
        let c = Client::new(p).unwrap().with_notices(Arc::new(move |state, m: String| {
            eprintln!("notice: {state:?} {m}");
            sink.lock().unwrap().push(m);
        }));
        (c, seen)
    }

    async fn ask(c: &Client) -> Result<String, betty_core::ModelError> {
        ask_it(c, "hi").await
    }

    async fn ask_it(c: &Client, what: &str) -> Result<String, betty_core::ModelError> {
        let messages = vec![Message::user(what)];
        let req = Request {
            system: "",
            messages: &messages,
            tools: &[],
            thinking_from: 0,
            max_tokens: Some(16),
        };
        c.complete(req, &|_| {}).await.map(|r| r.text)
    }

    fn start_line(port: u16) -> String {
        format!("start = \"exec python3 fake.py {port}\"\n")
    }

    fn alive(pid: u32) -> bool {
        // A zombie (exited, not yet reaped by whoever its parent now is) counts as gone.
        match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
            Ok(stat) => !stat.rsplit(')').next().unwrap_or("").trim_start().starts_with('Z'),
            Err(_) => false,
        }
    }

    /// The stand-in server, started by hand: it takes a moment to end when it is asked to.
    fn started_by_hand(dir: &Path, port: u16) -> std::process::Child {
        let slow = format!(
            "import os, signal, threading, time\n\
             def bye(*_): threading.Thread(target=lambda: (time.sleep(1), os._exit(0))).start()\n\
             signal.signal(signal.SIGTERM, bye)\n{FAKE}"
        );
        std::fs::write(dir.join("slow.py"), slow).unwrap();
        let child = std::process::Command::new("python3")
            .args(["slow.py", &port.to_string()])
            .current_dir(dir)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        std::fs::write(dir.join("pid"), child.id().to_string()).unwrap();
        for _ in 0..100 {
            if std::net::TcpStream::connect(("127.0.0.1", port)).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        child
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_restart_waits_for_a_server_started_by_hand_to_be_gone() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("by-hand");
        let mut old = started_by_hand(&dir, port);
        let p = profile(
            &dir,
            port,
            &format!("{}stop = \"kill $(cat pid) || true\"\n", start_line(port)),
        );
        let (c, _) = client(p);
        let server = c.server().unwrap();
        server.restart().await.unwrap();
        old.wait().unwrap();
        // The one that answers now is the new one.
        assert!(server.started_by_betty());
        assert_eq!(ask(&c).await.unwrap(), "hello");
        server.stop().await.unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_stop_command_that_stops_nothing_is_told() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("not-stopped");
        let mut old = started_by_hand(&dir, port);
        let p = profile(&dir, port, "stop = \"true\"\n");
        let (c, _) = client(p);
        let said = c.server().unwrap().stop().await.unwrap();
        assert!(said.contains("still answers at its address"), "{said}");
        old.kill().unwrap();
        old.wait().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn starts_waits_for_health_and_stops_the_whole_group() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("start");
        // The shell leaves a second process behind in the group, to see that stopping reaches it too; the server
        // waits a second before listening, like a model loading.
        let p = profile(
            &dir,
            port,
            &format!(
                "start = \"sleep 300 & echo $! > sleeper.pid; exec python3 fake.py {port} 1\"\nhealth = \"/health\"\n"
            ),
        );
        let (c, notices) = client(p);
        let keeper = c.server().unwrap();
        assert!(!keeper.status().await.answering);
        keeper.ensure_running().await.unwrap();
        let status = keeper.status().await;
        assert!(status.answering && status.pid.is_some(), "{status}");
        assert!(keeper.started_by_betty());
        assert_eq!(ask(&c).await.unwrap(), "hello");
        let sleeper: u32 = std::fs::read_to_string(dir.join("sleeper.pid"))
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        assert!(alive(sleeper));

        let said = keeper.stop().await.unwrap();
        assert!(said.contains("Stopped"), "{said}");
        assert!(!keeper.started_by_betty());
        assert!(!keeper.healthy().await);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !alive(sleeper),
            "the stray process in the server's group is still running"
        );
        // The log holds the start line and the server's own output.
        let log = std::fs::read_to_string(dir.join("server.log")).unwrap();
        assert!(
            log.contains("start: sleep 300") && log.contains("listening on"),
            "{log}"
        );
        assert!(
            notices
                .lock()
                .unwrap()
                .iter()
                .any(|n| n.starts_with("Started the model server"))
        );
        // Nothing left to stop at the end of the session.
        assert!(keeper.shutdown().await.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crashed_server_is_restarted_and_the_request_is_held_until_it_answers() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("crash");
        let (c, notices) = client(profile(&dir, port, &start_line(port)));
        let keeper = c.server().unwrap();
        keeper.ensure_running().await.unwrap();
        assert_eq!(ask(&c).await.unwrap(), "hello");
        let pid = keeper.status().await.pid.unwrap();
        // Crash it, the way the kernel ends a process that ran out of memory.
        kill_group(pid, Signal::Kill);
        tokio::time::sleep(Duration::from_millis(200)).await;

        assert_eq!(ask(&c).await.unwrap(), "hello");
        let status = keeper.status().await;
        assert!(status.answering);
        assert_ne!(status.pid, Some(pid), "a new server process should be running");
        assert!(
            status.last_exit.as_deref().unwrap_or("").contains("signal 9"),
            "{status}"
        );
        let said = notices.lock().unwrap().join("\n");
        assert!(
            said.contains("The model server stopped (was ended by signal 9"),
            "{said}"
        );
        assert!(said.contains("restarting it"), "{said}");

        // At the end of the session, Betty stops what it started.
        let stopped = keeper.shutdown().await.unwrap().unwrap();
        assert!(stopped.contains("Stopped"), "{stopped}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_request_dropped_during_a_restart_leaves_the_server_tracked() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("cancel");
        // The server takes two seconds to start listening, like a model loading.
        let (c, _) = client(profile(
            &dir,
            port,
            &format!("start = \"exec python3 fake.py {port} 2\"\n"),
        ));
        let keeper = c.server().unwrap();
        keeper.ensure_running().await.unwrap();
        kill_group(keeper.status().await.pid.unwrap(), Signal::Kill);
        tokio::time::sleep(Duration::from_millis(200)).await;
        // The person gives up on the request (Esc) while the server is being restarted.
        assert!(tokio::time::timeout(Duration::from_millis(700), ask(&c)).await.is_err());
        assert!(
            keeper.started_by_betty(),
            "the restarted server should still be Betty's to look after"
        );
        // The next request waits for that same server instead of starting a second one.
        let pid = keeper.status().await.pid;
        assert_eq!(ask(&c).await.unwrap(), "hello");
        assert_eq!(keeper.status().await.pid, pid);
        assert!(keeper.shutdown().await.unwrap().is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_profiles_stop_command_is_used_when_there_is_one() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("stopcmd");
        // `$$` is the shell's own process id, which `exec` hands on to the server.
        let lines = format!(
            "start = \"echo $$ > server.pid; exec python3 fake.py {port}\"\nstop = \"kill $(cat server.pid)\"\n"
        );
        let (c, _) = client(profile(&dir, port, &lines));
        let keeper = c.server().unwrap();
        keeper.ensure_running().await.unwrap();
        let said = keeper.stop().await.unwrap();
        assert!(said.contains("ran the profile's stop command"), "{said}");
        assert!(!said.contains("killed"), "{said}");
        assert!(!keeper.started_by_betty());
        assert!(!keeper.healthy().await);
        // A stop that was asked for is not a crash: the next request isn't held for a restart.
        let started = Instant::now();
        let e = ask(&c).await.unwrap_err().to_string();
        assert!(e.contains("was stopped") && e.contains("betty server start"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_released_server_outlives_its_keeper_and_a_later_keeper_can_stop_it() {
        if !have_python() || !cfg!(target_os = "linux") {
            return;
        }
        let (dir, port) = setup("release");
        // `betty server start`: start, wait, let go, exit.
        let (first, _) = client(profile(&dir, port, &start_line(port)));
        first.server().unwrap().ensure_running().await.unwrap();
        let pid = first.server().unwrap().status().await.pid.unwrap();
        first.server().unwrap().release();
        drop(first);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(alive(pid), "a released server should keep running");

        // A later run (`betty server status`, a session, `betty server stop`) finds it by its record.
        let (later, _) = client(profile(&dir, port, &start_line(port)));
        let keeper = later.server().unwrap();
        let status = keeper.status().await;
        assert_eq!(status.left_running, Some(pid), "{status}");
        assert!(
            status.to_string().contains("An earlier run of Betty started it"),
            "{status}"
        );
        // Asking for it to run doesn't start a second server.
        keeper.ensure_running().await.unwrap();
        assert!(!keeper.started_by_betty());
        assert_eq!(ask(&later).await.unwrap(), "hello");
        let said = keeper.stop().await.unwrap();
        assert!(said.contains("asked it to stop"), "{said}");
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!alive(pid));
        assert!(keeper.status().await.left_running.is_none());
        assert!(
            std::fs::read_to_string(dir.join("server.log.pid"))
                .unwrap()
                .starts_with("stopped "),
            "the record should say that it was stopped"
        );
        assert!(keeper.status().await.stopped);

        // A stale record (the process has gone) is never acted on.
        std::fs::write(dir.join("server.log.pid"), format!("{pid} 1\n")).unwrap();
        assert!(keeper.status().await.left_running.is_none());
        assert!(keeper.stop().await.unwrap_err().contains("no stop command"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_command_that_hands_the_server_to_a_service_is_waited_for() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("service");
        // Like `systemctl start`: the server is already running in a session of its own when the command exits with
        // status 0 (Popen returns only after the new process has detached and started the program).
        std::fs::write(
            dir.join("service.py"),
            format!(
                "import subprocess\n\
                 p = subprocess.Popen(['python3', 'fake.py', '{port}', '1'], start_new_session=True,\n\
                 \x20   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)\n\
                 open('svc.pid', 'w').write(str(p.pid))\n"
            ),
        )
        .unwrap();
        let lines = "start = \"python3 service.py\"\nstop = \"kill $(cat svc.pid)\"\nstart_timeout = 20\n";
        let (c, notices) = client(profile(&dir, port, lines));
        let keeper = c.server().unwrap();
        keeper.ensure_running().await.unwrap();
        assert!(!keeper.started_by_betty());
        assert!(
            notices
                .lock()
                .unwrap()
                .iter()
                .any(|n| n.contains("start command finished"))
        );
        assert_eq!(ask(&c).await.unwrap(), "hello");

        // Another session uses it too when it crashes. The start command brings it back, once for both.
        let (other, _) = client(profile(&dir, port, lines));
        assert_eq!(ask(&other).await.unwrap(), "hello");
        let first = std::fs::read_to_string(dir.join("svc.pid")).unwrap();
        assert!(
            std::process::Command::new("kill")
                .args(["-9", &first])
                .status()
                .unwrap()
                .success()
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = Instant::now();
        let (a, b) = tokio::join!(ask(&c), ask(&other));
        assert_eq!((a.unwrap(), b.unwrap()), ("hello".into(), "hello".into()));
        assert!(started.elapsed() < Duration::from_secs(15));
        let log = std::fs::read_to_string(dir.join("server.log")).unwrap();
        assert_eq!(log.matches("start: python3 service.py").count(), 2, "{log}");

        let said = keeper.stop().await.unwrap();
        assert!(said.contains("ran the profile's stop command"), "{said}");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!keeper.healthy().await);
        // Stopped by a person, it stays that way for the other session.
        assert!(ask(&other).await.unwrap_err().to_string().contains("was stopped"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn with_restart_off_a_crash_fails_the_request_with_the_reason() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("norestart");
        let (c, _) = client(profile(&dir, port, &format!("{}restart = false\n", start_line(port))));
        let keeper = c.server().unwrap();
        keeper.ensure_running().await.unwrap();
        kill_group(keeper.status().await.pid.unwrap(), Signal::Kill);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let e = ask(&c).await.unwrap_err().to_string();
        assert!(e.contains("restart = false"), "{e}");
        assert!(!keeper.healthy().await);
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Start the stand-in server outside the keeper, as a person would by hand.
    fn by_hand(dir: &Path, port: u16) -> std::process::Child {
        by_hand_loading(dir, port, 0)
    }

    /// [`by_hand`], with the server answering 503 for its first `loading` seconds.
    fn by_hand_loading(dir: &Path, port: u16, loading: u32) -> std::process::Child {
        std::process::Command::new("python3")
            .arg(dir.join("fake.py"))
            .arg(port.to_string())
            .arg("0")
            .arg(loading.to_string())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    }

    async fn wait_for(c: &Client) {
        for _ in 0..80 {
            if c.server().unwrap().healthy().await {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("the stand-in server didn't start");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_restarted_by_hand_is_waited_for_within_hold() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("hold");
        let (c, notices) = client(profile(&dir, port, "hold = 20\n"));
        let mut first = by_hand(&dir, port);
        wait_for(&c).await;
        assert_eq!(ask(&c).await.unwrap(), "hello");
        first.kill().unwrap();
        first.wait().unwrap();
        // Someone starts it again two seconds later; meanwhile the request waits.
        let dir2 = dir.clone();
        let again = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(2));
            by_hand(&dir2, port)
        });
        let started = Instant::now();
        assert_eq!(ask(&c).await.unwrap(), "hello");
        assert!(started.elapsed() >= Duration::from_secs(1));
        let said = notices.lock().unwrap().join("\n");
        assert!(said.contains("waiting up to 20 seconds"), "{said}");
        assert!(said.contains("is back"), "{said}");
        // Betty didn't start it, so it isn't Betty's to stop at the end, and without a stop command it can't be.
        let keeper = c.server().unwrap();
        assert!(keeper.shutdown().await.is_none());
        assert!(keeper.stop().await.unwrap_err().contains("no stop command"));
        let mut second = again.join().unwrap();
        second.kill().unwrap();
        second.wait().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_that_is_still_loading_is_waited_for() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("loading");
        let (c, notices) = client(profile(&dir, port, "hold = 20\n"));
        // Started by hand a moment ago, and answering 503 for two seconds while it loads its model. The request is
        // held, not failed, even though this session has never seen the server answer.
        let mut server = by_hand_loading(&dir, port, 2);
        let keeper = c.server().unwrap();
        for _ in 0..80 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert!(!keeper.healthy().await);
        assert_eq!(ask(&c).await.unwrap(), "hello");
        let said = notices.lock().unwrap().join("\n");
        assert!(said.contains("may still be loading"), "{said}");
        assert!(!keeper.started_by_betty());
        server.kill().unwrap();
        server.wait().unwrap();

        // With hold = 0 the 503 is the answer, as it would be without a [server] table.
        let mut server = by_hand_loading(&dir, port, 30);
        let (c, _) = client(profile(&dir, port, "hold = 0\n"));
        for _ in 0..80 {
            if tokio::net::TcpStream::connect(("127.0.0.1", port)).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let e = ask(&c).await.unwrap_err();
        assert!(
            matches!(e, betty_core::ModelError::Server { status: Some(503), .. }),
            "{e}"
        );
        server.kill().unwrap();
        server.wait().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn waiting_gives_up_with_a_clear_error() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("giveup");
        // A server that went away and doesn't come back within hold.
        let (c, _) = client(profile(&dir, port, "hold = 1\n"));
        let mut first = by_hand(&dir, port);
        wait_for(&c).await;
        assert_eq!(ask(&c).await.unwrap(), "hello");
        first.kill().unwrap();
        first.wait().unwrap();
        let e = ask(&c).await.unwrap_err().to_string();
        assert!(e.contains("didn't come back within 1 second."), "{e}");
        assert!(e.contains("Start it by hand"), "{e}");

        // A server that was never seen isn't waited for at all: the person has simply not started it.
        let (c, _) = client(profile(&dir, port, &start_line(port)));
        let started = Instant::now();
        let e = ask(&c).await.unwrap_err().to_string();
        assert!(e.contains("isn't running") && e.contains("betty server start"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!c.server().unwrap().started_by_betty());

        // A start command that never makes a server is stopped after start_timeout, with the end of its log.
        let (c, _) = client(profile(
            &dir,
            port,
            "start = \"echo loading weights; exec sleep 60\"\nstart_timeout = 2\n",
        ));
        let e = c.server().unwrap().ensure_running().await.unwrap_err();
        assert!(
            e.contains("didn't answer within 2 seconds") && e.contains("so it was stopped"),
            "{e}"
        );
        assert!(e.contains("loading weights"), "{e}");
        assert!(!c.server().unwrap().started_by_betty());

        // One that exits at once fails straight away, saying how it ended.
        let (c, _) = client(profile(&dir, port, "start = \"echo no such model >&2; exit 3\"\n"));
        let started = Instant::now();
        let e = c.server().unwrap().ensure_running().await.unwrap_err();
        assert!(
            e.contains("exited with status 3 before it was ready") && e.contains("no such model"),
            "{e}"
        );
        assert!(started.elapsed() < Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn auto_start_starts_a_missing_server_for_the_first_request() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("auto");
        let (c, _) = client(profile(&dir, port, &format!("{}auto_start = true\n", start_line(port))));
        assert_eq!(ask(&c).await.unwrap(), "hello");
        assert!(c.server().unwrap().started_by_betty());
        // Dropping the client (Betty exiting without a tidy stop) still ends the server.
        let pid = c.server().unwrap().status().await.pid.unwrap();
        drop(c);
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(!alive(pid), "the server outlived its keeper");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A session that starts the server when it needs it and leaves it running (`betty ask --start-server`).
    fn starting(dir: &Path, port: u16, server: &str) -> Profile {
        let mut p = profile(dir, port, server);
        p.look_after_server(true);
        p
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn sessions_that_need_the_same_server_at_once_start_one() {
        if !have_python() || !cfg!(target_os = "linux") {
            return;
        }
        let (dir, port) = setup("together");
        let lines = format!("start = \"echo x >> starts; exec python3 fake.py {port} 1\"\n");
        let sessions: Vec<_> = (0..4).map(|_| client(starting(&dir, port, &lines))).collect();
        let answers = futures_join(sessions.iter().map(|(c, _)| ask(c))).await;
        assert!(answers.iter().all(|a| a.as_deref() == Ok("hello")), "{answers:?}");
        let starts = || std::fs::read_to_string(dir.join("starts")).unwrap().lines().count();
        assert_eq!(starts(), 1);

        // It crashes, and all of them want it at once: whoever is first starts it again, for everyone.
        let pid = sessions
            .iter()
            .find_map(|(c, _)| c.server().unwrap().state.lock().unwrap().proc.as_ref().map(|p| p.pgid))
            .unwrap();
        kill_group(pid, Signal::Kill);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let answers = futures_join(sessions.iter().map(|(c, _)| ask(c))).await;
        assert!(answers.iter().all(|a| a.as_deref() == Ok("hello")), "{answers:?}");
        assert_eq!(starts(), 2);
        // The sessions end, and the server stays.
        for (c, _) in &sessions {
            assert!(c.server().unwrap().shutdown().await.is_none());
        }
        drop(sessions);
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (c, _) = client(profile(&dir, port, &start_line(port)));
        assert!(c.server().unwrap().healthy().await);
        c.server().unwrap().stop().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    async fn futures_join<T>(all: impl Iterator<Item = impl Future<Output = T>>) -> Vec<T> {
        let mut all: Vec<_> = all.map(Box::pin).collect();
        let mut done: Vec<Option<T>> = all.iter().map(|_| None).collect();
        std::future::poll_fn(|cx| {
            for (f, d) in all.iter_mut().zip(done.iter_mut()) {
                if d.is_none()
                    && let std::task::Poll::Ready(v) = f.as_mut().poll(cx)
                {
                    *d = Some(v);
                }
            }
            if done.iter().all(Option::is_some) {
                std::task::Poll::Ready(())
            } else {
                std::task::Poll::Pending
            }
        })
        .await;
        done.into_iter().flatten().collect()
    }

    /// `betty server start`: start it, wait, let go.
    async fn left_running(p: Profile) -> u32 {
        let (first, _) = client(p);
        let keeper = first.server().unwrap();
        keeper.ensure_running().await.unwrap();
        let pid = keeper.status().await.pid.unwrap();
        keeper.release();
        pid
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_crash_is_noticed_by_a_session_that_did_not_start_the_server() {
        if !have_python() || !cfg!(target_os = "linux") {
            return;
        }
        let (dir, port) = setup("noticed");
        let pid = left_running(profile(&dir, port, &start_line(port))).await;
        let (c, notices) = client(profile(&dir, port, &start_line(port)));
        assert_eq!(ask(&c).await.unwrap(), "hello");
        kill_group(pid, Signal::Kill);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let started = Instant::now();
        assert_eq!(ask(&c).await.unwrap(), "hello");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "it waited for `hold` to run out"
        );
        let said = notices.lock().unwrap().join("\n");
        assert!(said.contains("its process has gone); restarting it"), "{said}");
        assert!(said.contains("is ready"), "{said}");
        // It was to outlive the session that started it, so this one leaves it running too.
        assert!(c.server().unwrap().shutdown().await.is_none());
        drop(c);
        tokio::time::sleep(Duration::from_millis(300)).await;

        // A profile that says not to restart it is listened to.
        let (c, _) = client(profile(&dir, port, &format!("{}restart = false\n", start_line(port))));
        assert_eq!(ask(&c).await.unwrap(), "hello");
        let pid = c.server().unwrap().status().await.left_running.unwrap();
        kill_group(pid, Signal::Kill);
        tokio::time::sleep(Duration::from_millis(200)).await;
        let e = ask(&c).await.unwrap_err();
        assert!(e.unreachable() && e.to_string().contains("restart = false"), "{e}");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_reply_that_a_crash_cut_off_is_asked_for_again() {
        if !have_python() || !cfg!(target_os = "linux") {
            return;
        }
        let (dir, port) = setup("partway");
        let (c, notices) = client(starting(&dir, port, &start_line(port)));
        // The whole reply comes, not the piece from before the crash with it.
        assert_eq!(ask_it(&c, "crash once").await.unwrap(), "hello");
        let said = notices.lock().unwrap().join("\n");
        assert!(said.contains("restarting it"), "{said}");
        // A request that brings the server down every time isn't sent for ever.
        let e = ask_it(&c, "crash always").await.unwrap_err();
        assert!(
            e.unreachable()
                && e.to_string()
                    .contains("the request itself may be what stops the server"),
            "{e}"
        );
        // The next one works.
        assert_eq!(ask(&c).await.unwrap(), "hello");
        // A session like this one leaves its server running at the end.
        c.server().unwrap().stop().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_a_person_stopped_stays_stopped() {
        if !have_python() || !cfg!(target_os = "linux") {
            return;
        }
        let (dir, port) = setup("purpose");
        left_running(profile(&dir, port, &start_line(port))).await;
        // Even a session that starts its server when it needs it.
        let (c, _) = client(starting(&dir, port, &start_line(port)));
        assert_eq!(ask(&c).await.unwrap(), "hello");
        // `betty server stop`, from somewhere else.
        let (other, _) = client(profile(&dir, port, &start_line(port)));
        other.server().unwrap().stop().await.unwrap();
        let started = Instant::now();
        let e = ask(&c).await.unwrap_err();
        assert!(e.unreachable() && e.to_string().contains("was stopped"), "{e}");
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!c.server().unwrap().healthy().await);
        // A session that begins after that starts it.
        let (later, _) = client(starting(&dir, port, &start_line(port)));
        assert_eq!(ask(&later).await.unwrap(), "hello");
        // And the first one goes on with it.
        assert_eq!(ask(&c).await.unwrap(), "hello");
        // Starting it afresh isn't stopping it: a session using it waits.
        let pid = c.server().unwrap().status().await.left_running.unwrap();
        other.server().unwrap().restart().await.unwrap();
        assert_ne!(other.server().unwrap().status().await.pid, Some(pid));
        assert_eq!(ask(&c).await.unwrap(), "hello");
        other.server().unwrap().stop().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_start_from_somewhere_else_is_waited_for_longer_than_hold() {
        if !have_python() || !cfg!(target_os = "linux") {
            return;
        }
        let (dir, port) = setup("elsewhere");
        let (c, _) = client(profile(&dir, port, "hold = 2\n"));
        let mut first = by_hand(&dir, port);
        wait_for(&c).await;
        assert_eq!(ask(&c).await.unwrap(), "hello");
        first.kill().unwrap();
        first.wait().unwrap();
        // Someone presses Start a moment later, and the model takes longer to load than `hold`.
        let (other, _) = client(profile(
            &dir,
            port,
            &format!("start = \"exec python3 fake.py {port} 4\"\n"),
        ));
        let started = Instant::now();
        let (answer, begun) = tokio::join!(ask(&c), async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            other.server().unwrap().ensure_running().await
        });
        assert_eq!(answer.unwrap(), "hello");
        begun.unwrap();
        assert!(started.elapsed() > Duration::from_secs(4));
        other.server().unwrap().stop().await.unwrap();

        // One that dies while loading isn't waited for until the end of time.
        let (c, _) = client(profile(&dir, port, "hold = 2\n"));
        let mut first = by_hand(&dir, port);
        wait_for(&c).await;
        first.kill().unwrap();
        first.wait().unwrap();
        let (bad, _) = client(profile(&dir, port, "start = \"echo out of memory; sleep 2; exit 1\"\n"));
        let started = Instant::now();
        let (answer, begun) = tokio::join!(ask(&c), bad.server().unwrap().ensure_running());
        assert!(begun.is_err());
        let e = answer.unwrap_err().to_string();
        assert!(
            e.contains("stopped before it was ready") && e.contains("out of memory"),
            "{e}"
        );
        assert!(started.elapsed() < Duration::from_secs(15));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn without_a_table_a_server_here_is_still_watched() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("bare");
        let text = format!("api = \"chat\"\nbase_url = \"http://127.0.0.1:{port}/v1\"\nretries = 0\n");
        let mut p = Profile::from_toml(&text, "test").unwrap();
        assert!(Client::new(p.clone()).unwrap().server().is_none());
        p.look_after_server(true);
        let (c, _) = client(p);
        let e = c.server().unwrap().start_if_auto().await.unwrap_err();
        assert!(e.contains("has to be started by hand"), "{e}");
        assert!(!c.server().unwrap().status().await.can_start);
        let mut server = by_hand(&dir, port);
        wait_for(&c).await;
        assert_eq!(ask(&c).await.unwrap(), "hello");
        server.kill().unwrap();
        server.wait().unwrap();
        // One out on the network has nothing here to look after.
        let mut p = Profile::from_toml("api = \"chat\"\nbase_url = \"https://api.example.com/v1\"\n", "t").unwrap();
        p.look_after_server(true);
        assert!(p.server.is_none());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_table_from_an_untrusted_place_never_runs() {
        let (dir, port) = setup("untrusted");
        let marker = dir.join("ran");
        let mut p = profile(
            &dir,
            port,
            &format!("start = \"touch {}\"\nauto_start = true\n", marker.display()),
        );
        p.server_allowed = false;
        assert!(p.server_blocked().is_some());
        let (c, _) = client(p);
        assert!(c.server().is_none());
        let e = ask(&c).await.unwrap_err();
        assert!(matches!(e, betty_core::ModelError::Unreachable(_)), "{e}");
        assert!(!marker.exists(), "the untrusted start command ran");
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_server_that_says_it_is_loading_is_not_ready() {
        if !have_python() {
            return;
        }
        let (dir, port) = setup("says-loading");
        let lines = format!("start = \"exec python3 fake.py {port} 0 0 2\"\nhealth = \"/health\"\n");
        let (c, _) = client(profile(&dir, port, &lines));
        let keeper = c.server().unwrap();
        let started = Instant::now();
        keeper.ensure_running().await.unwrap();
        assert!(started.elapsed() >= Duration::from_millis(1500));
        assert!(keeper.healthy().await);
        keeper.stop().await.unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn only_a_plain_word_counts_as_loading() {
        assert!(still_loading(br#"{"status": "ok", "loading": true}"#));
        assert!(still_loading(br#"{"status": "loading model"}"#));
        for ready in [
            &br#"{"status": "ok", "loading": false}"#[..],
            br#"{"status": "ok", "loaded": false}"#,
            br#"{"data": [{"id": "loading"}]}"#,
            b"OK",
            b"",
        ] {
            assert!(!still_loading(ready), "{}", String::from_utf8_lossy(ready));
        }
    }

    #[test]
    fn health_targets() {
        let base = "http://127.0.0.1:8080/v1";
        assert_eq!(
            health_target("", Api::Chat, base),
            Health::Get {
                url: "http://127.0.0.1:8080/v1/models".into(),
                auth: true
            }
        );
        assert_eq!(
            health_target("", Api::Messages, base),
            Health::Tcp("127.0.0.1:8080".into())
        );
        assert_eq!(
            health_target("/health", Api::Messages, base),
            Health::Get {
                url: "http://127.0.0.1:8080/health".into(),
                auth: true
            }
        );
        assert_eq!(
            health_target("http://10.0.0.5:9000/ready", Api::Chat, base),
            Health::Get {
                url: "http://10.0.0.5:9000/ready".into(),
                auth: false
            }
        );
        assert_eq!(
            health_target("tcp", Api::Chat, "https://example.invalid/v1"),
            Health::Tcp("example.invalid:443".into())
        );
        assert_eq!(
            health_target("tcp", Api::Chat, "http://[::1]:8000/v1"),
            Health::Tcp("[::1]:8000".into())
        );
    }

    #[test]
    fn log_names_are_safe() {
        let mut p = Profile::builtin("llama-cpp").unwrap();
        p.name = "Qwen 3 on the rig/../x".into();
        assert_eq!(log_name(&p), "qwen-3-on-the-rig-..-x");
        p.source = "/home/me/.config/betty/profiles/rig.toml".into();
        assert_eq!(log_name(&p), "rig");
    }
}
