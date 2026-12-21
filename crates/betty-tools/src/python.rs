//! `python`: one Python interpreter per session that keeps its state between calls.
//!
//! The model often wants to work something out step by step: load a file once, then look at it several ways. Running
//! `python3 -c` through `bash` each time loses everything in between, so this tool keeps one long-lived `python3`
//! process for the session. Variables, imports and definitions made in one call are there in the next, and a final
//! bare expression shows its value, the way an interactive prompt does.
//!
//! ## How the interpreter is driven
//!
//! The interpreter runs a small driver program (the `DRIVER` constant below) passed with `-c`. It talks over two
//! pipes, so that nothing the code prints can be mistaken for the driver's answer:
//!
//! - **Requests** arrive on standard input, one JSON line each (an id and the code). The driver keeps a private copy
//!   of that pipe and points file descriptor 0 at `/dev/null`, so code that reads standard input (or a program it
//!   starts) can't swallow the requests.
//! - **Replies** go out on standard output, which the driver keeps for itself: it takes a private copy (which
//!   programs the code starts don't inherit) and points file descriptor 1 at standard error. A reply is one JSON line
//!   carrying the request's id, the value of a final expression or the traceback, and any charts.
//! - **The code's output**, from Python or from programs it starts, all arrives on standard error, in the order it
//!   was written. When the code has finished, the driver writes a mark there (the byte `0x1e`, the request's id, the
//!   byte `0x1f`) just before the reply, so Betty knows where this call's output ends. The id is 128 random bits
//!   chosen fresh for every request, so the code won't print it by chance; and if the mark goes missing (the code
//!   redirected standard error, say), Betty waits only a moment for it and loses nothing but the end of the output.
//!
//! An interrupt (SIGINT) raises `KeyboardInterrupt` only while the code is running. One that arrives between requests
//! is ignored, so it can't break the conversation with the driver. The driver puts its handler back before every
//! request, in case the code replaced it.
//!
//! ## Time limits and failures
//!
//! When a call runs past its limit, the interpreter is sent SIGINT. If the driver answers within a moment, the
//! interpreter and its variables are kept. If it doesn't (the code ignores the interrupt, or is stuck inside a C
//! library), the interpreter's processes are killed and the next call starts a fresh one; the model is told the state
//! was lost. When the interpreter dies by itself (`os._exit`, a crash, the system running out of memory), the call
//! says so and the next call starts a fresh one. A call that is cancelled (the person stops the turn) leaves its code
//! running; the next call interrupts it first, and says what became of it.
//!
//! ## The sandbox
//!
//! The interpreter runs the model's code, so it starts through [`Sandbox::command`] exactly as `bash` commands do:
//! inside the sandbox when it is active, outside it otherwise (in which case the permission policy has already asked,
//! because the tool's kind is [`ToolKind::Execute`]). An interpreter keeps the regime it was started under, so when
//! the sandbox is switched on or off during the session (full access), the next call restarts it under the new one
//! and says so.

use crate::{args, sandbox::Sandbox};
use betty_core::{BoxFuture, Image, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use serde_json::{Value, json};
use std::{
    collections::hash_map::RandomState,
    hash::{BuildHasher, Hasher},
    path::Path,
    process::{ExitStatus, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{Child, ChildStderr, ChildStdin, ChildStdout},
};

/// How long a call may run when no limit is given, in seconds.
const DEFAULT_TIMEOUT: u64 = 120;
/// The longest limit a call may ask for, in seconds.
const MAX_TIMEOUT: u64 = 600;
/// How long a new interpreter gets to say it is ready (starting the sandbox included).
const START_LIMIT: Duration = Duration::from_secs(20);
/// How long an interrupted interpreter gets to answer before it is killed.
const GRACE: Duration = Duration::from_millis(1500);
/// How long to wait for the end of a call's output once its reply has come, or for the last of a dead interpreter's
/// output. The mark normally arrives before the reply; this only matters when something went wrong with it.
const SETTLE: Duration = Duration::from_millis(500);
/// How much of a call's output is kept from its start, and from its end. What lies between is dropped as it
/// arrives, so code that prints without end can't fill the memory.
const HEAD_CAP: usize = 128 * 1024;
const TAIL_CAP: usize = 128 * 1024;
/// The longest reply line accepted from the driver (pictures make it large).
const MAX_REPLY: usize = 24 * 1024 * 1024;

/// The program run inside the interpreter. Its own names live inside a function, so the namespace the person's code
/// sees is the plain `__main__` one (which also lets `pickle` find classes the code defines).
const DRIVER: &str = r#"
def _repl():
    import ast, base64, io, json, linecache, os, signal, sys, traceback, warnings
    g = sys.modules['__main__'].__dict__
    g.pop('_repl', None)
    requests = os.fdopen(os.dup(0), 'r', encoding='utf-8', errors='replace')
    reply_fd = os.dup(1)
    null = os.open(os.devnull, os.O_RDONLY)
    os.dup2(null, 0)
    os.close(null)
    os.dup2(2, 1)
    sys.argv = ['']
    warnings.filterwarnings('ignore', message='.*non-interactive.*')
    here = sys._getframe().f_code.co_filename
    state = {'running': False}

    def on_interrupt(signum, frame):
        # Only the person's code is interrupted; an interrupt between requests was meant for code that has finished.
        if state['running']:
            raise KeyboardInterrupt

    def clip(text, limit):
        if len(text) <= limit:
            return text
        half = limit // 2
        return text[:half] + '\n[... %d characters cut ...]\n' % (len(text) - 2 * half) + text[-half:]

    def failure():
        # The traceback without the driver's own frames: the ones that ran the cell, and the interrupt handler.
        kind, value, tb = sys.exc_info()
        while tb is not None and tb.tb_frame.f_code.co_filename == here:
            tb = tb.tb_next
        te = traceback.TracebackException(kind, value, tb)
        te.stack = traceback.StackSummary.from_list(
            [f for f in te.stack if not (f.filename == here and f.name == 'on_interrupt')])
        return clip(''.join(te.format()), 20000)

    def run(code, n):
        name = '<cell %d>' % n
        linecache.cache[name] = (len(code), None, code.splitlines(True), name)
        try:
            tree = ast.parse(code, name, 'exec')
            last = None
            if tree.body and isinstance(tree.body[-1], ast.Expr):
                last = ast.Expression(tree.body.pop().value)
            body = compile(tree, name, 'exec') if tree.body else None
            expr = compile(last, name, 'eval') if last is not None else None
        except Exception:
            return {'error': clip(''.join(traceback.format_exception_only(*sys.exc_info()[:2])), 20000)}
        try:
            signal.signal(signal.SIGINT, on_interrupt)
        except Exception:
            pass
        try:
            state['running'] = True
            if body is not None:
                exec(body, g)
            value = None
            if expr is not None:
                v = eval(expr, g)
                if v is not None:
                    g['_'] = v
                    value = clip(repr(v), 10000)
            state['running'] = False
            return {'value': value}
        except KeyboardInterrupt:
            state['running'] = False
            return {'error': failure(), 'interrupted': True}
        except BaseException:
            state['running'] = False
            return {'error': failure()}
        finally:
            state['running'] = False

    def figures():
        plt = sys.modules.get('matplotlib.pyplot')
        if plt is None:
            return []
        out = []
        try:
            for num in plt.get_fignums()[:4]:
                buf = io.BytesIO()
                plt.figure(num).savefig(buf, format='png', dpi=100, bbox_inches='tight')
                data = buf.getvalue()
                if len(data) <= 4000000:
                    out.append(base64.b64encode(data).decode('ascii'))
        finally:
            plt.close('all')
        return out

    def send(tag, obj):
        for stream in (sys.stdout, sys.stderr):
            try:
                stream.flush()
            except BaseException:
                pass
        try:
            os.write(2, ('\x1e' + tag + '\x1f').encode('ascii'))
        except OSError:
            pass
        obj['id'] = tag
        data = (json.dumps(obj) + '\n').encode('ascii')
        while data:
            data = data[os.write(reply_fd, data):]

    signal.signal(signal.SIGINT, on_interrupt)
    send('ready', {'pid': os.getpid()})
    n = 0
    while True:
        try:
            line = requests.readline()
        except KeyboardInterrupt:
            continue
        if not line:
            break
        try:
            req = json.loads(line)
            tag = str(req['id'])
            code = str(req.get('code', ''))
        except Exception:
            continue
        n += 1
        try:
            result = run(code, n)
        except KeyboardInterrupt:
            result = {'error': 'KeyboardInterrupt', 'interrupted': True}
        try:
            result['images'] = figures()
        except BaseException as e:
            result['images'] = []
            result['figure_error'] = clip(repr(e), 500)
        send(tag, result)

_repl()
"#;

/// The interpreter's processes, for stopping them.
///
/// The process group's id is the first process's id (the sandbox's starter, or the shell that execs Python), and is
/// safe to signal only until that process has been reaped (see `Group` in `shell.rs` for the reasoning). Under
/// bubblewrap, Python is the first process's child and leads a session and group of its own, so it is signalled too,
/// as long as it is certainly still that child.
#[derive(Debug)]
struct Killer {
    /// The first process, and so the group's id.
    leader: Option<u32>,
    /// The Python process, as it reported itself. The same as the leader unless bubblewrap started it.
    python: AtomicI32,
    /// The leader hasn't been reaped.
    live: AtomicBool,
}

impl Killer {
    fn new(leader: Option<u32>) -> Arc<Killer> {
        Arc::new(Killer {
            leader,
            python: AtomicI32::new(0),
            live: AtomicBool::new(leader.is_some()),
        })
    }

    /// The Python process's id, when it is certainly still ours: it is the unreaped leader, or the unreaped leader's
    /// child (bubblewrap starts the command as its child). Anything else could be a stranger with a reused id.
    fn python_pid(&self) -> Option<i32> {
        let pid = self.python.load(Ordering::SeqCst);
        let leader = self.leader? as i32;
        if pid <= 0 || !self.live.load(Ordering::SeqCst) {
            return None;
        }
        if pid == leader || parent_of(pid) == Some(leader) {
            Some(pid)
        } else {
            None
        }
    }

    /// Ask the code to stop (SIGINT, which the driver turns into `KeyboardInterrupt`).
    ///
    /// Inside the sandbox's own process namespace, Python reports the id it has there (2, say), which means nothing
    /// out here. Then the signal goes to the sandbox helper, which passes it on to the command; under bubblewrap,
    /// which passes nothing on, it goes to the descendant of the leader whose id inside its namespace is the one
    /// Python reported.
    fn interrupt(&self) {
        #[cfg(unix)]
        {
            use nix::{sys::signal, unistd::Pid};
            if let Some(pid) = self.python_pid() {
                let _ = signal::kill(Pid::from_raw(pid), signal::Signal::SIGINT);
                return;
            }
            let (Some(leader), true) = (self.leader, self.live.load(Ordering::SeqCst)) else {
                return;
            };
            let reported = self.python.load(Ordering::SeqCst);
            let target = descendant_with_inner_pid(leader as i32, reported).unwrap_or(leader as i32);
            let _ = signal::kill(Pid::from_raw(target), signal::Signal::SIGINT);
        }
    }

    /// Kill the interpreter and everything it started, once. Safe to call any number of times.
    fn kill(&self) {
        let python = self.python_pid();
        if !self.live.swap(false, Ordering::SeqCst) {
            return;
        }
        #[cfg(unix)]
        {
            use nix::{sys::signal, unistd::Pid};
            if let Some(pid) = python {
                // Under bubblewrap Python leads a group of its own; elsewhere this is the leader's group again.
                let _ = signal::killpg(Pid::from_raw(pid), signal::Signal::SIGKILL);
                let _ = signal::kill(Pid::from_raw(pid), signal::Signal::SIGKILL);
            }
            if let Some(leader) = self.leader {
                let _ = signal::killpg(Pid::from_raw(leader as i32), signal::Signal::SIGKILL);
            }
        }
        #[cfg(not(unix))]
        let _ = python;
    }

    /// The leader has just been reaped: kill whatever it left running in its group, now, and never signal again.
    fn reaped(&self) {
        if self.live.swap(false, Ordering::SeqCst) {
            #[cfg(unix)]
            if let Some(leader) = self.leader {
                use nix::{sys::signal, unistd::Pid};
                let _ = signal::killpg(Pid::from_raw(leader as i32), signal::Signal::SIGKILL);
            }
        }
    }
}

/// A process's parent, from `/proc` (Linux only; None elsewhere or when it can't be read).
fn parent_of(pid: i32) -> Option<i32> {
    let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
    status
        .lines()
        .find_map(|l| l.strip_prefix("PPid:"))
        .and_then(|v| v.trim().parse().ok())
}

/// A call's output: the start and the end are kept, the middle dropped once there is too much.
#[derive(Default)]
struct Collector {
    head: Vec<u8>,
    tail: Vec<u8>,
    dropped: usize,
}

impl Collector {
    fn push(&mut self, mut bytes: &[u8]) {
        let room = HEAD_CAP.saturating_sub(self.head.len());
        if room > 0 {
            let take = room.min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }
        self.tail.extend_from_slice(bytes);
        if self.tail.len() > TAIL_CAP {
            let cut = self.tail.len() - TAIL_CAP;
            self.tail.drain(..cut);
            self.dropped += cut;
        }
    }

    fn text(&self) -> String {
        if self.dropped == 0 {
            let mut all = self.head.clone();
            all.extend_from_slice(&self.tail);
            String::from_utf8_lossy(&all).into_owned()
        } else {
            format!(
                "{}\n[... {} bytes of output cut ...]\n{}",
                String::from_utf8_lossy(&self.head),
                self.dropped,
                String::from_utf8_lossy(&self.tail)
            )
        }
    }
}

/// How waiting for a reply ended.
enum Got {
    /// The driver replied.
    Reply(Value),
    /// The interpreter's reply pipe closed without a reply: it has died.
    Ended,
    /// The time ran out.
    TimedOut,
    /// The driver said something that doesn't make sense (a reply too long, or not JSON).
    Garbled(String),
}

/// A running interpreter.
struct Interp {
    child: Child,
    stdin: ChildStdin,
    /// The driver's replies.
    replies: ChildStdout,
    /// The code's output (and, before the driver starts, the interpreter's own complaints).
    output: ChildStderr,
    /// Bytes read from either pipe but not handled yet.
    reply_buf: Vec<u8>,
    out_buf: Vec<u8>,
    /// The pipes have closed.
    replies_ended: bool,
    output_ended: bool,
    killer: Arc<Killer>,
    /// It was started inside the sandbox.
    sandboxed: bool,
    /// Its first process has ended (and been reaped), with this status.
    exited: Option<ExitStatus>,
    /// The id of a request whose reply was never read, because the call that sent it was cancelled.
    pending: Option<String>,
}

impl Drop for Interp {
    fn drop(&mut self) {
        // The child is also killed and reaped when dropped (kill_on_drop), but that reaches only the first process.
        self.killer.kill();
    }
}

impl Interp {
    /// Read until the reply to request `tag` arrives, handing the output before the request's mark to `out`.
    async fn read_until(&mut self, tag: &str, out: &mut Collector, deadline: Instant) -> Got {
        let mark: Vec<u8> = [&[0x1e][..], tag.as_bytes(), &[0x1f][..]].concat();
        let mut out_chunk = vec![0u8; 16 * 1024];
        let mut reply_chunk = vec![0u8; 64 * 1024];
        let mut deadline = deadline;
        let mut settling = false;
        let mut marked = false;
        let mut reply: Option<Value> = None;
        loop {
            if !marked {
                if let Some(pos) = find(&self.out_buf, &mark) {
                    out.push(&self.out_buf[..pos]);
                    self.out_buf.drain(..pos + mark.len());
                    marked = true;
                } else {
                    // Hand on everything but what could be the start of the mark.
                    let keep = if self.output_ended { 0 } else { mark.len() - 1 };
                    if self.out_buf.len() > keep {
                        let cut = self.out_buf.len() - keep;
                        out.push(&self.out_buf[..cut]);
                        self.out_buf.drain(..cut);
                    }
                }
            }
            while reply.is_none()
                && let Some(end) = self.reply_buf.iter().position(|b| *b == b'\n')
            {
                let line: Vec<u8> = self.reply_buf.drain(..=end).collect();
                match serde_json::from_slice::<Value>(&line[..end]) {
                    Ok(v) if v.get("id").and_then(Value::as_str) == Some(tag) => reply = Some(v),
                    // A reply to an earlier request that nobody waits for any more.
                    Ok(_) => {}
                    Err(e) => return Got::Garbled(format!("its reply wasn't JSON ({e})")),
                }
            }
            if reply.is_none() && self.reply_buf.len() > MAX_REPLY {
                return Got::Garbled("its reply was too long".into());
            }
            if reply.is_some() || self.replies_ended || self.exited.is_some() {
                if (reply.is_some() && marked) || self.output_ended {
                    break;
                }
                // The rest of the output should be there already; don't wait long for it.
                if !settling {
                    settling = true;
                    deadline = deadline.min(Instant::now() + SETTLE);
                }
            }
            tokio::select! {
                read = self.output.read(&mut out_chunk), if !self.output_ended => match read {
                    Ok(0) | Err(_) => self.output_ended = true,
                    Ok(n) => self.out_buf.extend_from_slice(&out_chunk[..n]),
                },
                read = self.replies.read(&mut reply_chunk), if !self.replies_ended => match read {
                    Ok(0) | Err(_) => self.replies_ended = true,
                    Ok(n) => self.reply_buf.extend_from_slice(&reply_chunk[..n]),
                },
                status = self.child.wait(), if self.exited.is_none() => {
                    if let Ok(status) = status {
                        self.exited = Some(status);
                        // Anything it left running is killed, so the pipes close and the rest of the output drains.
                        self.killer.reaped();
                    }
                },
                _ = tokio::time::sleep_until(deadline.into()) => break,
            }
        }
        if !marked {
            // Whatever is left belongs to this call; a missing mark mustn't hide the end of the output.
            out.push(&std::mem::take(&mut self.out_buf));
        }
        match reply {
            Some(v) => Got::Reply(v),
            None if self.replies_ended || self.exited.is_some() => Got::Ended,
            None => Got::TimedOut,
        }
    }

    /// Kill it, wait a moment for the first process to end, and describe how it ended.
    async fn ending(&mut self) -> String {
        self.kill().await;
        match self.exited {
            Some(status) => describe(status),
            None => "it couldn't be waited for".into(),
        }
    }

    /// Kill it now, and wait a moment for the first process to be reaped.
    async fn kill(&mut self) {
        self.killer.kill();
        if self.exited.is_none()
            && let Ok(Ok(status)) = tokio::time::timeout(Duration::from_secs(2), self.child.wait()).await
        {
            self.exited = Some(status);
        }
    }
}

fn describe(status: ExitStatus) -> String {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            let name = match sig {
                6 => " (SIGABRT, an abort)",
                9 => " (SIGKILL; the system may have run out of memory)",
                11 => " (SIGSEGV, a crash)",
                _ => "",
            };
            return format!("it was ended by signal {sig}{name}");
        }
    }
    match status.code() {
        Some(c) => format!("it exited with code {c}"),
        None => "it ended".into(),
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || hay.len() < needle.len() {
        return None;
    }
    hay.windows(needle.len()).position(|w| w == needle)
}

/// 128 random bits as hex, for a request's id. The standard library's hasher keys are random for each instance, which
/// is plenty here: the id only has to be something the person's code won't print by chance.
fn new_tag() -> String {
    let mut out = String::new();
    for _ in 0..2 {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(
            SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
        );
        out.push_str(&format!("{:016x}", h.finish()));
    }
    out
}

/// Quote text for the shell, in single quotes.
fn quote(text: &str) -> String {
    format!("'{}'", text.replace('\'', r"'\''"))
}

/// The session's interpreter, shared by the `python` tool and whoever ends the session.
pub struct Python {
    sandbox: Arc<Sandbox>,
    program: String,
    interp: tokio::sync::Mutex<Option<Interp>>,
    /// The running interpreter's processes, reachable without waiting for a call in progress (for [`Python::stop`]).
    killer: Mutex<Option<Arc<Killer>>>,
}

impl Python {
    /// An interpreter (not started until the first call) that runs `python3` through the session's sandbox.
    pub fn new(sandbox: Arc<Sandbox>) -> Self {
        Self::with_program(sandbox, "python3")
    }

    /// The same, running another Python program (a virtual environment's `python`, say). It must be Python 3.8 or
    /// later.
    pub fn with_program(sandbox: Arc<Sandbox>, program: impl Into<String>) -> Self {
        Python {
            sandbox,
            program: program.into(),
            interp: tokio::sync::Mutex::new(None),
            killer: Mutex::new(None),
        }
    }

    /// Stop the interpreter and everything it started (the session is ending). Returns at once, also while a call is
    /// running (that call then reports that the interpreter ended), and is safe to call any number of times.
    pub fn stop(&self) {
        if let Some(killer) = self.killer.lock().unwrap_or_else(|e| e.into_inner()).take() {
            killer.kill();
        }
        if let Ok(mut interp) = self.interp.try_lock() {
            *interp = None;
        }
    }

    async fn start(&self, cwd: &Path) -> Result<Interp, String> {
        let sandboxed = self.sandbox.active();
        let script = format!("exec {} -u -c {}", quote(&self.program), quote(DRIVER));
        let mut cmd = self.sandbox.command(&script, cwd);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            // Charts are drawn off screen, and returned as pictures.
            .env("MPLBACKEND", "Agg")
            .env("PYTHONIOENCODING", "utf-8")
            .env("PYTHONUNBUFFERED", "1")
            .env("PYTHON_COLORS", "0")
            .env("NO_COLOR", "1")
            .env("TERM", "dumb")
            .env("PAGER", "cat");
        #[cfg(unix)]
        cmd.process_group(0);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Couldn't start the Python interpreter: {e}."))?;
        let (Some(stdin), Some(replies), Some(output)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Err("Couldn't connect to the Python interpreter's input and output.".into());
        };
        let killer = Killer::new(child.id());
        let mut interp = Interp {
            child,
            stdin,
            replies,
            output,
            reply_buf: Vec::new(),
            out_buf: Vec::new(),
            replies_ended: false,
            output_ended: false,
            killer: killer.clone(),
            sandboxed,
            exited: None,
            pending: None,
        };
        let mut out = Collector::default();
        match interp.read_until("ready", &mut out, Instant::now() + START_LIMIT).await {
            Got::Reply(v) => {
                let pid = v.get("pid").and_then(Value::as_i64).unwrap_or(0);
                killer.python.store(pid as i32, Ordering::SeqCst);
                *self.killer.lock().unwrap_or_else(|e| e.into_inner()) = Some(killer);
                Ok(interp)
            }
            Got::TimedOut => {
                interp.kill().await;
                Err(format!(
                    "The Python interpreter didn't start within {} seconds.",
                    START_LIMIT.as_secs()
                ))
            }
            Got::Garbled(why) => {
                interp.kill().await;
                Err(format!("The Python interpreter didn't start properly: {why}."))
            }
            Got::Ended => {
                let how = interp.ending().await;
                if interp.exited.and_then(|s| s.code()) == Some(127) {
                    return Err(format!(
                        "Python 3 isn't installed here ({} wasn't found). Ask the person to install it: the python3 \
                         package on Debian, Ubuntu and Fedora, python on Arch.",
                        self.program
                    ));
                }
                let said = betty_core::tool::clip_middle(out.text().trim(), 2_000);
                Err(format!(
                    "The Python interpreter didn't start ({how}).{}",
                    if said.is_empty() {
                        String::new()
                    } else {
                        format!(" It said:\n{said}")
                    }
                ))
            }
        }
    }

    async fn run(&self, code: &str, limit: Duration, restart: bool, ctx: &ToolCtx) -> ToolOutput {
        let mut guard = self.interp.lock().await;
        let mut notes: Vec<String> = Vec::new();
        if restart {
            if guard.take().is_some() {
                notes.push("Started a fresh interpreter; earlier variables are gone.".into());
            }
        } else if let Some(interp) = guard.as_mut() {
            let exited = match interp.exited {
                Some(status) => Some(status),
                None => interp.child.try_wait().ok().flatten(),
            };
            if let Some(status) = exited {
                interp.exited = Some(status);
                interp.killer.reaped();
                notes.push(format!(
                    "The interpreter had ended since the last call ({}), so a fresh one was started; earlier \
                     variables are gone.",
                    describe(status)
                ));
                *guard = None;
            } else if interp.sandboxed != self.sandbox.active() {
                notes.push(format!(
                    "The sandbox was switched {} since the interpreter started, so it was restarted {}; earlier \
                     variables are gone.",
                    if interp.sandboxed { "off" } else { "on" },
                    if interp.sandboxed { "outside it" } else { "inside it" },
                ));
                *guard = None;
            } else if let Some(old) = interp.pending.take() {
                // The call that sent the last request was cancelled before its reply came. Interrupt whatever is
                // still running and wait for that reply, so the conversation is back in step.
                interp.killer.interrupt();
                let mut thrown_away = Collector::default();
                match interp.read_until(&old, &mut thrown_away, Instant::now() + GRACE).await {
                    Got::Reply(_) => notes.push(
                        "The previous run was cancelled before it finished and was interrupted; what it had set up \
                         to that point is kept."
                            .into(),
                    ),
                    _ => {
                        notes.push(
                            "The previous run was cancelled before it finished and didn't stop when interrupted, so \
                             the interpreter was restarted; earlier variables are gone."
                                .into(),
                        );
                        *guard = None;
                    }
                }
            }
        }
        if guard.is_none() {
            match self.start(&ctx.cwd).await {
                Ok(interp) => *guard = Some(interp),
                Err(e) => return ToolOutput::err(with_notes(&notes, e)),
            }
        }
        let Some(interp) = guard.as_mut() else {
            return ToolOutput::err("The Python interpreter couldn't be started.");
        };
        if code.trim().is_empty() {
            notes.push("A fresh interpreter is ready.".into());
            return ToolOutput::ok(with_notes(&notes, String::new()));
        }

        let tag = new_tag();
        let request = format!("{}\n", json!({"id": tag, "code": code}));
        let written = match interp.stdin.write_all(request.as_bytes()).await {
            Ok(()) => interp.stdin.flush().await,
            Err(e) => Err(e),
        };
        if let Err(e) = written {
            let how = interp.ending().await;
            *guard = None;
            return ToolOutput::err(with_notes(
                &notes,
                format!("The interpreter couldn't take the code ({e}; {how}). Call again to start a fresh one."),
            ));
        }
        interp.pending = Some(tag.clone());
        let mut out = Collector::default();
        let got = match interp.read_until(&tag, &mut out, Instant::now() + limit).await {
            Got::TimedOut => {
                interp.killer.interrupt();
                match interp.read_until(&tag, &mut out, Instant::now() + GRACE).await {
                    Got::Reply(v) => {
                        interp.pending = None;
                        notes.push(format!(
                            "Stopped after {} seconds with an interrupt (KeyboardInterrupt); the interpreter and its \
                             variables are kept. Use a longer timeout if it needs more time.",
                            limit.as_secs()
                        ));
                        return reply_output(notes, &out, &v, true, ctx.max_output);
                    }
                    Got::Ended => Got::Ended,
                    _ => {
                        interp.kill().await;
                        *guard = None;
                        notes.push(format!(
                            "Stopped after {} seconds: it didn't stop when interrupted, so the interpreter was killed. \
                             Its variables are lost; the next call starts a fresh one.",
                            limit.as_secs()
                        ));
                        return ToolOutput::err(with_notes(&notes, output_text(&out, ctx.max_output, 0)));
                    }
                }
            }
            other => other,
        };
        match got {
            Got::Reply(v) => {
                interp.pending = None;
                reply_output(notes, &out, &v, false, ctx.max_output)
            }
            Got::Ended | Got::TimedOut => {
                let how = interp.ending().await;
                *guard = None;
                notes.push(format!(
                    "The interpreter ended while running this code ({how}). Its variables are lost; the next call \
                     starts a fresh one."
                ));
                ToolOutput::err(with_notes(&notes, output_text(&out, ctx.max_output, 0)))
            }
            Got::Garbled(why) => {
                interp.kill().await;
                *guard = None;
                notes.push(format!(
                    "The interpreter's answer couldn't be read ({why}), so it was stopped. Its variables are lost; \
                     the next call starts a fresh one."
                ));
                ToolOutput::err(with_notes(&notes, output_text(&out, ctx.max_output, 0)))
            }
        }
    }
}

impl Drop for Python {
    fn drop(&mut self) {
        self.stop();
    }
}

fn with_notes(notes: &[String], body: String) -> String {
    let mut text: String = notes.iter().map(|n| format!("[{n}]\n")).collect();
    text.push_str(&body);
    text.trim_end().to_string()
}

/// The printed output, cut in the middle so that it and `reserved` more characters (the value or the traceback, which
/// matter most) fit in `max_output`.
fn output_text(out: &Collector, max_output: usize, reserved: usize) -> String {
    let budget = max_output.saturating_sub(reserved + 300).max(1_000);
    betty_core::tool::clip_middle(out.text().trim_end(), budget)
}

/// The model's view of a reply: the output, then the value or the traceback, then any pictures.
fn reply_output(notes: Vec<String>, out: &Collector, reply: &Value, stopped: bool, max_output: usize) -> ToolOutput {
    let error = reply.get("error").and_then(Value::as_str);
    let result = error.or_else(|| reply.get("value").and_then(Value::as_str));
    let mut body = output_text(out, max_output, result.map_or(0, |r| r.chars().count()));
    let mut add = |part: &str| {
        if !body.is_empty() {
            body.push('\n');
        }
        body.push_str(part.trim_end());
    };
    if let Some(result) = result {
        add(result);
    }
    let mut notes = notes;
    if let Some(e) = reply.get("figure_error").and_then(Value::as_str) {
        notes.push(format!("The open charts couldn't be saved as pictures: {e}"));
    }
    let images: Vec<Image> = reply
        .get("images")
        .and_then(Value::as_array)
        .map(|list| {
            list.iter()
                .filter_map(Value::as_str)
                .map(|data| Image {
                    media_type: "image/png".into(),
                    data: data.to_string(),
                })
                .collect()
        })
        .unwrap_or_default();
    if !images.is_empty() {
        let n = images.len();
        add(&format!(
            "[{n} chart{} returned as picture{}]",
            if n == 1 { "" } else { "s" },
            if n == 1 { "" } else { "s" }
        ));
    }
    let mut text = with_notes(&notes, body);
    if text.is_empty() {
        text = "(no output)".into();
    }
    let mut output = if error.is_some() || stopped {
        ToolOutput::err(text)
    } else {
        ToolOutput::ok(text)
    };
    for image in images {
        output = output.with_image(image);
    }
    output
}

/// `python`: run code in the session's interpreter.
pub struct PythonTool(pub Arc<Python>);

impl Tool for PythonTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "python".into(),
            description: "Run Python code in one interpreter that keeps variables, imports and definitions between \
                          calls. Returns what it prints and the value of a final expression; matplotlib charts come \
                          back as pictures."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "code": {"type": "string"},
                    "timeout": {"type": "integer", "description": "Seconds before it is interrupted (default 120, at most 600)."},
                    "restart": {"type": "boolean", "description": "Start a fresh interpreter first."}
                },
                "required": ["code"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Execute
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let restart = args::opt_bool(args, "restart").unwrap_or(false);
            let code = match args.get("code") {
                Some(Value::String(c)) => c.as_str(),
                None | Some(Value::Null) if restart => "",
                _ => match args::text(args, "code") {
                    Ok(c) => c,
                    Err(e) => return e,
                },
            };
            if code.trim().is_empty() && !restart {
                return ToolOutput::err("The code is empty.");
            }
            let limit = args::opt_u64(args, "timeout")
                .unwrap_or(DEFAULT_TIMEOUT)
                .clamp(1, MAX_TIMEOUT);
            // Stay inside the loop's own limit for tool calls, leaving time to interrupt and answer.
            let limit = Duration::from_secs(limit).min(
                ctx.timeout
                    .saturating_sub(Duration::from_secs(3))
                    .max(Duration::from_secs(1)),
            );
            self.0.run(code, limit, restart, ctx).await
        })
    }
}

/// The process below `leader` (at most a few levels down) whose id inside its own process namespace is `inner`,
/// read from the last field of the `NSpid:` line in `/proc/<pid>/status`. None when there is none, or off Linux.
#[cfg(unix)]
fn descendant_with_inner_pid(leader: i32, inner: i32) -> Option<i32> {
    if inner <= 0 {
        return None;
    }
    let entries = std::fs::read_dir("/proc").ok()?;
    for e in entries.flatten() {
        let Some(pid) = e.file_name().to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        if pid == leader {
            continue;
        }
        let Ok(status) = std::fs::read_to_string(format!("/proc/{pid}/status")) else {
            continue;
        };
        let nspid = status
            .lines()
            .find_map(|l| l.strip_prefix("NSpid:"))
            .and_then(|l| l.split_whitespace().last())
            .and_then(|n| n.parse::<i32>().ok());
        if nspid != Some(inner) {
            continue;
        }
        let mut up = pid;
        for _ in 0..4 {
            match parent_of(up) {
                Some(p) if p == leader => return Some(pid),
                Some(p) if p > 1 => up = p,
                _ => break,
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collector_keeps_start_and_end() {
        let mut c = Collector::default();
        c.push(b"START");
        for _ in 0..100 {
            c.push(&[b'x'; 10_000]);
        }
        c.push(b"END");
        let text = c.text();
        assert!(text.starts_with("START"));
        assert!(text.ends_with("END"));
        assert!(text.contains("bytes of output cut"));
        assert!(text.len() < HEAD_CAP + TAIL_CAP + 100);
    }

    #[test]
    fn quoting_survives_single_quotes() {
        assert_eq!(quote("it's"), r"'it'\''s'");
    }

    #[test]
    fn tags_differ() {
        assert_ne!(new_tag(), new_tag());
        assert_eq!(new_tag().len(), 32);
    }

    #[test]
    fn find_locates_a_needle() {
        assert_eq!(find(b"abc\x1etag\x1f{}", b"\x1etag\x1f"), Some(3));
        assert_eq!(find(b"ab", b"abc"), None);
    }

    #[test]
    fn a_long_output_leaves_room_for_the_traceback() {
        let mut c = Collector::default();
        c.push(&[b'x'; 100_000]);
        let reply = json!({"error": "Traceback (most recent call last):\nValueError: boom", "images": []});
        let out = reply_output(Vec::new(), &c, &reply, false, 5_000);
        assert!(out.is_error);
        assert!(out.text.ends_with("ValueError: boom"));
        assert!(out.text.chars().count() <= 5_000);
    }
}
