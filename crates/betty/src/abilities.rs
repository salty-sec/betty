//! The tools and hooks that came with milestone 4: the checks after each edit, the notebook and lasting memory,
//! Python, the web tools, the page tools, throwaway VMs and serial ports.
//!
//! Each is offered only when it can work on this machine (a browser for the page tools, QEMU for VMs, a serial
//! port for the serial tool, Python for the python tool) and when the person hasn't switched it off with
//! `[tools] disabled`, because every tool in the list is read before the model can answer: a tool that can't work
//! here only makes the opening longer. `docs/settings.md` lists the settings each one reads.

use betty_checks::{Checks, ChecksConfig, Finish, PageErrors};
use betty_core::{BoxFuture, Event, Hooks, Sink, Tool, ToolCall, ToolOutput};
use betty_memory::{Memory, MemoryTool, Notebook, NotebookTool};
use betty_page::{Containment, PageConfig, Pages, find_browser};
use betty_tools::{
    localnet, paths,
    python::{Python, PythonTool},
    sandbox::Sandbox,
    serial::{Serial, SerialTool},
    settings::Settings,
};
use betty_vm::{VmConfig, Vms};
use betty_web::WebConfig;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    },
};

/// What the abilities are made from.
pub struct Options<'a> {
    pub project: &'a Path,
    /// The folder whose lasting notes are used: the project, or for a worktree, the folder it was made from.
    pub notes: &'a Path,
    pub settings: &'a Settings,
    pub trusted: bool,
    pub sandbox: Arc<Sandbox>,
    /// Where the notebook is kept beside the session log, so a resumed session gets it back. None: memory only.
    pub notebook_file: Option<PathBuf>,
    pub sink: Arc<dyn Sink>,
}

/// The abilities for one session, and the shared parts that need stopping when it ends.
pub struct Abilities {
    /// In the order the model sees them, after the built-in tools.
    pub tools: Vec<Arc<dyn Tool>>,
    /// The checks and the notebook, for the agent's hook list.
    pub hooks: Vec<Arc<dyn Hooks>>,
    /// The lasting notes' indexes, for the end of the system prompt.
    pub opening: Option<String>,
    /// For the person: what was left out and why.
    pub notices: Vec<String>,
    pub notebook: Option<Arc<Notebook>>,
    python: Option<Arc<Python>>,
    serial: Option<Arc<Serial>>,
    pages: Option<Arc<Pages>>,
    vms: Option<Arc<Vms>>,
}

/// The page checker the checks use after an HTML file changes: the page tools' own browser, in a tab of its own.
struct PageCheck(Arc<Pages>);

impl PageErrors for PageCheck {
    fn errors<'a>(&'a self, file: &'a Path) -> BoxFuture<'a, Result<Vec<String>, String>> {
        Box::pin(self.0.page_errors(file))
    }
}

/// The session's sandbox as the page tools know it: what holds their browser, and whose private `localhost` it shares.
struct PageSandbox(Arc<Sandbox>);

impl Containment for PageSandbox {
    fn has_localhost(&self) -> bool {
        self.0.has_localhost()
    }
    fn servers_can_be_opened(&self) -> bool {
        self.0.has_localhost() || !self.0.empties_network()
    }
    fn serves(&self, port: u16) -> bool {
        self.0.serves(port)
    }
    fn computer_serves(&self, port: u16) -> bool {
        localnet::computer_listening(port)
    }
    fn browser(&self, program: &Path, read: &[PathBuf], write: &[PathBuf], private: bool) -> Option<Command> {
        self.0.browser(program, read, write, private)
    }
    fn connect(&self, port: u16) -> Option<Command> {
        self.0.connect(port)
    }
}

/// Points a model that starts a browser with a command to the page tools.
///
/// Models know how to take a screenshot from a shell and try it, and in the sandbox it fails: a browser needs its own
/// folder in the home folder, and namespaces a command can't make. The errors say nothing about the way that works, so
/// a model may go on trying one browser and driver after the other. This says it once the first one fails, and again
/// if it goes on.
struct BrowserByHand {
    /// The page tools are offered in this session.
    page_tools: bool,
    said: AtomicU32,
}

impl BrowserByHand {
    /// How often to say it in one session.
    const TIMES: u32 = 3;

    fn new(page_tools: bool) -> Self {
        BrowserByHand {
            page_tools,
            said: AtomicU32::new(0),
        }
    }

    /// Whether a command or script starts a browser, or a program that drives one.
    fn starts_browser(script: &str) -> bool {
        const PROGRAMS: [&str; 12] = [
            "firefox",
            "firefox-esr",
            "geckodriver",
            "chromedriver",
            "chromium",
            "chromium-browser",
            "google-chrome",
            "google-chrome-stable",
            "playwright",
            "puppeteer",
            "selenium",
            "wkhtmltoimage",
        ];
        script
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .any(|word| PROGRAMS.contains(&word))
    }

    /// Whether what it printed looks like it went wrong. Browsers often say so and still end without an error code,
    /// and so does a command that passes their output on to `head`.
    fn failed(output: &ToolOutput) -> bool {
        let text = output.text.to_lowercase();
        output.is_error
            || [
                "error",
                "fail",
                "denied",
                "not permitted",
                "not found",
                "no such",
                "cannot",
                "can't",
                "timed out",
            ]
            .iter()
            .any(|w| text.contains(w))
    }
}

impl Hooks for BrowserByHand {
    fn after_tool<'a>(&'a self, call: &'a ToolCall, output: &'a ToolOutput) -> BoxFuture<'a, Option<String>> {
        Box::pin(async move {
            let script = match call.name.as_str() {
                "bash" => &call.args["command"],
                "python" => &call.args["code"],
                _ => return None,
            };
            if !Self::starts_browser(script.as_str()?) || !Self::failed(output) {
                return None;
            }
            if self.said.fetch_add(1, Ordering::Relaxed) >= Self::TIMES {
                return None;
            }
            Some(if self.page_tools {
                "[note: a browser doesn't start from a command here. Use look_at_page (a picture of the page and its \
                 errors), read_page, click and type instead: they bring their own browser, and open the project's \
                 files and servers you start on localhost]"
                    .into()
            } else {
                "[note: this session has no browser to look at pages with, and one can't be started from a command. \
                 Finish the work without it, and say in your answer that the page wasn't looked at in a browser]"
                    .into()
            })
        })
    }
}

/// Whether a program can be run: a path that exists, or a name found on `PATH`.
fn installed(program: &str) -> bool {
    let p = Path::new(program);
    if p.components().count() > 1 {
        return p.is_file();
    }
    std::env::var_os("PATH").is_some_and(|path| std::env::split_paths(&path).any(|d| d.join(program).is_file()))
}

/// Whether this machine has a serial port the serial tool could open.
fn serial_ports_present() -> bool {
    if !cfg!(target_os = "linux") {
        return false;
    }
    let Ok(entries) = std::fs::read_dir("/dev") else {
        return false;
    };
    entries.flatten().any(|e| {
        let name = e.file_name();
        let name = name.to_string_lossy();
        name.starts_with("ttyUSB") || name.starts_with("ttyACM")
    }) || Path::new("/dev/serial/by-id").is_dir()
}

/// The QEMU program for this machine's architecture.
fn qemu_program() -> &'static str {
    if cfg!(target_arch = "aarch64") {
        "qemu-system-aarch64"
    } else {
        "qemu-system-x86_64"
    }
}

impl Abilities {
    pub fn build(o: Options<'_>) -> Abilities {
        let s = o.settings;
        let disabled = |name: &str| s.tools.disabled.iter().any(|d| d == name);
        let mut tools: Vec<Arc<dyn Tool>> = Vec::new();
        let mut hooks: Vec<Arc<dyn Hooks>> = Vec::new();
        let mut notices = Vec::new();

        let notebook = (!disabled("notebook")).then(|| Arc::new(Notebook::new(o.notebook_file.clone())));
        if let Some(nb) = &notebook {
            tools.push(Arc::new(NotebookTool(nb.clone())));
            hooks.push(nb.clone());
        }

        let mut opening = None;
        if !disabled("memory") {
            let memory = Arc::new(Memory::new(Memory::default_user_dir(), o.notes));
            opening = memory.opening_text();
            tools.push(Arc::new(MemoryTool(memory)));
        }

        let program = s.python.program.clone().unwrap_or_else(|| "python3".into());
        let program = paths::expand_home(&program).display().to_string();
        let python = if disabled("python") {
            None
        } else if installed(&program) {
            let py = Arc::new(Python::with_program(o.sandbox.clone(), program));
            tools.push(Arc::new(PythonTool(py.clone())));
            Some(py)
        } else {
            notices.push(format!(
                "python: {program} wasn't found, so the python tool isn't offered (install python3, or set [python] \
                 program)"
            ));
            None
        };

        let web = WebConfig {
            searxng: s.web.searxng.clone(),
            max_chars: s.web.max_chars.unwrap_or(WebConfig::default().max_chars),
            ..WebConfig::default()
        };
        tools.extend(betty_web::tools(&web).into_iter().filter(|t| !disabled(&t.spec().name)));

        let browser = s.pages.browser.as_deref().map(paths::expand_home);
        let page_names = ["look_at_page", "read_page", "click", "type"];
        let pages = if page_names.iter().all(|n| disabled(n)) {
            None
        } else {
            match find_browser(browser.as_deref()) {
                Ok(found) => {
                    let mut cfg = PageConfig::new(o.project);
                    cfg.browser = Some(found);
                    cfg.allow_external = s.pages.allow_external.unwrap_or(false);
                    cfg.sandbox = s.pages.sandbox;
                    cfg.width = s.pages.width.unwrap_or(cfg.width);
                    cfg.height = s.pages.height.unwrap_or(cfg.height);
                    let pages = Arc::new(Pages::contained(cfg, Arc::new(PageSandbox(o.sandbox.clone()))));
                    tools.extend(
                        betty_page::tools(pages.clone())
                            .into_iter()
                            .filter(|t| !disabled(&t.spec().name)),
                    );
                    Some(pages)
                }
                Err(why) => {
                    notices.push(format!("page tools: not offered, because no browser was found. {why}"));
                    None
                }
            }
        };

        // Only where commands are held back: without the sandbox, a browser may well start.
        if o.sandbox.wanted() {
            hooks.push(Arc::new(BrowserByHand::new(pages.is_some())));
        }

        let vm_names = ["vm", "vm_get", "vm_run", "vm_internet"];
        let vms = if vm_names.iter().all(|n| disabled(n)) {
            None
        } else if installed(qemu_program()) && installed("qemu-img") && installed("ssh") {
            let d = VmConfig::default();
            let vms = Arc::new(Vms::new(VmConfig {
                project: o.project.to_path_buf(),
                dir: s.vms.dir.as_deref().map(paths::expand_home),
                image: s.vms.image.clone(),
                image_sha256: s.vms.image_sha256.clone(),
                memory_mb: s.vms.memory_mb.unwrap_or(d.memory_mb),
                cpus: s.vms.cpus.unwrap_or(d.cpus),
                disk_gb: s.vms.disk_gb.unwrap_or(d.disk_gb),
                keep_running: s.vms.keep_running.unwrap_or(false),
            }));
            tools.extend(
                betty_vm::tools(vms.clone())
                    .into_iter()
                    .filter(|t| !disabled(&t.spec().name)),
            );
            Some(vms)
        } else {
            notices.push(format!(
                "VMs: not offered, because {}, qemu-img and ssh aren't all installed (see docs/vms.md)",
                qemu_program()
            ));
            None
        };

        let serial = if !disabled("serial") && (s.serial.always.unwrap_or(false) || serial_ports_present()) {
            let serial = Arc::new(Serial::new(s.serial.log_dir.as_deref().map(paths::expand_home)));
            tools.push(Arc::new(SerialTool(serial.clone())));
            Some(serial)
        } else {
            None
        };

        let mut checks = ChecksConfig::new(o.project);
        checks.syntax = s.checks.syntax.unwrap_or(true);
        checks.finish = s.checks.finish.as_deref().map_or(Finish::Auto, Finish::from_setting);
        checks.trusted = o.trusted;
        let page_check = pages.clone().map(|p| Arc::new(PageCheck(p)) as Arc<dyn PageErrors>);
        let sink = o.sink.clone();
        let checks = Checks::new(checks, page_check).with_notices(move |message| sink.emit(Event::Notice { message }));
        if let Some(cmd) = checks.check_command() {
            notices.push(format!(
                "checks: before finishing, the model is asked to run `{cmd}` after a change"
            ));
        }
        hooks.push(Arc::new(checks));

        Abilities {
            tools,
            hooks,
            opening,
            notices,
            notebook,
            python,
            serial,
            pages,
            vms,
        }
    }

    /// Stop what the session started: the interpreter, open ports, the browser and the VMs (unless they are to be
    /// kept running).
    pub async fn shutdown(&self) {
        if let Some(p) = &self.python {
            p.stop();
        }
        if let Some(s) = &self.serial {
            s.close_all();
        }
        if let Some(p) = &self.pages {
            p.shutdown().await;
        }
        if let Some(v) = &self.vms {
            v.stop_all().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn a_browser_started_by_hand_is_pointed_to_the_page_tools() {
        let bash = |command: &str| ToolCall::new("1", "bash", json!({"command": command}));
        let failed = ToolOutput::ok("Error: cannot open display\n[exit code 0]");
        let hook = BrowserByHand::new(true);
        let shot = bash("timeout 20 firefox --headless --screenshot out.png index.html 2>&1 | head");
        let note = hook.after_tool(&shot, &failed).await.unwrap();
        assert!(note.contains("look_at_page"), "{note}");
        // Not when it worked, not for other commands, and not for ever.
        assert_eq!(hook.after_tool(&shot, &ToolOutput::ok("saved out.png")).await, None);
        assert_eq!(hook.after_tool(&bash("cat firefoxes.txt"), &failed).await, None);
        let script = ToolCall::new("2", "python", json!({"code": "from selenium import webdriver"}));
        assert!(
            hook.after_tool(&script, &ToolOutput::err("ModuleNotFoundError"))
                .await
                .is_some()
        );
        assert!(hook.after_tool(&shot, &failed).await.is_some());
        assert_eq!(hook.after_tool(&shot, &failed).await, None);
        // Without the page tools, the advice is to go on without.
        let note = BrowserByHand::new(false).after_tool(&shot, &failed).await.unwrap();
        assert!(
            note.contains("wasn't looked at") && !note.contains("look_at_page"),
            "{note}"
        );
    }
}
