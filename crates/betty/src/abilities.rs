//! The tools and hooks that came with milestone 4: the checks after each edit, the notebook and lasting memory,
//! Python, the web tools, the page tools, throwaway VMs and serial ports.
//!
//! Each is offered only when it can work on this machine (a browser for the page tools, QEMU for VMs, a serial
//! port for the serial tool, Python for the python tool) and when the person hasn't switched it off with
//! `[tools] disabled`, because every tool in the list is read before the model can answer: a tool that can't work
//! here only makes the opening longer. `docs/settings.md` lists the settings each one reads.

use betty_checks::{Checks, ChecksConfig, Finish, PageErrors};
use betty_core::{BoxFuture, Event, Hooks, Sink, Tool};
use betty_memory::{Memory, MemoryTool, Notebook, NotebookTool};
use betty_page::{PageConfig, Pages, find_browser};
use betty_tools::{
    paths,
    python::{Python, PythonTool},
    sandbox::Sandbox,
    serial::{Serial, SerialTool},
    settings::Settings,
};
use betty_vm::{VmConfig, Vms};
use betty_web::WebConfig;
use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

/// What the abilities are made from.
pub struct Options<'a> {
    pub project: &'a Path,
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
            let memory = Arc::new(Memory::new(Memory::default_user_dir(), o.project));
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
                    let pages = Arc::new(Pages::new(cfg));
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
