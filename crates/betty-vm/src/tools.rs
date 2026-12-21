//! The tools the model uses: `vm` (make, start, stop, delete, list, snapshot, revert, screen, put), `vm_get` (copy a
//! file out of a VM), `vm_run` (a command inside a VM) and `vm_internet` (the internet switch).
//!
//! `vm` and `vm_run` are of the `Isolated` kind: what they do happens inside a throwaway machine with no way out to
//! the person's system or network, so they run without asking, plan mode included. The one way they touch the
//! project is `put`, which only reads a project file, as `read` does. Copying a file out is a write to the project,
//! so it is a tool of its own, `vm_get`, of the `Edit` kind with the destination as its subject: the permission
//! policy judges it exactly as it judges `write` (it asks outside the accept-edits mode, plan mode refuses it, and
//! rules name its path). `vm_internet` is of the `Network` kind, so turning a VM's internet on is judged like any
//! other tool that reaches out.

use crate::vms::Vms;
use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec, tool::clip_middle};
use betty_tools::args;
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

/// The four VM tools, in the order the model sees them (`vm`, `vm_get`, `vm_run`, `vm_internet`), sharing one set of
/// VMs.
pub fn tools(vms: Arc<Vms>) -> Vec<Arc<dyn Tool>> {
    vec![
        Arc::new(VmTool(vms.clone())),
        Arc::new(VmGet(vms.clone())),
        Arc::new(VmRun(vms.clone())),
        Arc::new(VmInternet(vms)),
    ]
}

/// How long a long job (a boot, a snapshot) may take within one call: the call's own limit, less a margin so the
/// answer arrives before the loop stops waiting.
fn budget(ctx: &ToolCtx) -> Duration {
    ctx.timeout
        .saturating_sub(Duration::from_secs(15))
        .clamp(Duration::from_secs(30), Duration::from_secs(30 * 60))
}

/// A result for the model, with the folder VMs are kept in left out of the text ([`Vms::tidy`]).
fn done(vms: &Vms, result: Result<String, String>) -> ToolOutput {
    match result {
        Ok(text) => ToolOutput::ok(vms.tidy(text)),
        Err(text) => ToolOutput::err(vms.tidy(text)),
    }
}

/// A VM name argument, required.
fn name(args: &Value) -> Result<&str, ToolOutput> {
    args::text(args, "name").map(str::trim)
}

/// `vm`: everything about a VM except running commands in it.
pub struct VmTool(pub Arc<Vms>);

impl Tool for VmTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vm".into(),
            description: "Throwaway Ubuntu VMs for installs and risky changes, with no internet unless turned on. \
                          The first new downloads a 600 MB image; booting can take minutes."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["new", "start", "stop", "delete", "list", "snapshot", "revert", "screen", "put"]
                    },
                    "name": {"type": "string", "description": "VM name: lower-case letters, digits, hyphens."},
                    "snapshot": {"type": "string"},
                    "path": {"type": "string", "description": "Project file to copy in (put)."},
                    "vm_path": {"type": "string", "description": "Where in the VM (put)."},
                    "memory": {"type": "integer", "description": "MB (new)."},
                    "cpus": {"type": "integer", "description": "(new)"}
                },
                "required": ["action"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Isolated
    }
    fn subject(&self, args: &Value) -> Option<String> {
        let action = args.get("action").and_then(Value::as_str)?;
        let name = args.get("name").and_then(Value::as_str).unwrap_or("");
        let mut s = format!("{action} {name}");
        if let Some(path) = args.get("path").and_then(Value::as_str) {
            s.push(' ');
            s.push_str(path);
        }
        Some(s.trim().to_string())
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self.act(args, ctx).await {
                Ok(out) | Err(out) => out,
            }
        })
    }
}

impl VmTool {
    async fn act(&self, args: &Value, ctx: &ToolCtx) -> Result<ToolOutput, ToolOutput> {
        let vms = &self.0;
        let action = args::text(args, "action")?.trim().to_lowercase();
        let done = |result| done(vms, result);
        if action == "list" {
            return Ok(done(vms.list(args::opt_text(args, "name").map(str::trim)).await));
        }
        if action == "get" {
            return Err(ToolOutput::err(
                "Copying a file out of a VM is the vm_get tool's job; vm only copies files in (put).",
            ));
        }
        let name = name(args)?;
        let as_u32 = |key: &str| args::opt_u64(args, key).map(|n| n.min(u64::from(u32::MAX)) as u32);
        let snapshot = || args::text(args, "snapshot").map(str::trim);
        Ok(match action.as_str() {
            "new" | "create" => done(vms.create(name, as_u32("memory"), as_u32("cpus"), budget(ctx)).await),
            "start" => done(vms.start(name, budget(ctx)).await),
            "stop" => done(vms.stop(name).await),
            "delete" => done(vms.delete(name).await),
            "snapshot" => done(vms.snapshot(name, snapshot()?, budget(ctx)).await),
            "revert" => done(vms.revert(name, snapshot()?, budget(ctx)).await),
            "screen" => match vms.screen(name).await {
                Ok(image) => ToolOutput::ok(format!("The screen of VM {name}.")).with_image(image),
                Err(e) => ToolOutput::err(vms.tidy(e)),
            },
            "put" => {
                let local = betty_tools::paths::resolve(&ctx.cwd, args::path(args, "path")?);
                let remote = args::path(args, "vm_path")?;
                done(vms.put(name, &local, remote, budget(ctx)).await)
            }
            other => ToolOutput::err(format!(
                "{other:?} isn't an action; use new, start, stop, delete, list, snapshot, revert, screen or put."
            )),
        })
    }
}

/// `vm_get`: copy a file out of a running VM into the project, as a new file.
pub struct VmGet(pub Arc<Vms>);

impl Tool for VmGet {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vm_get".into(),
            description: "Copy a file out of a running VM into the project as a new file (it never replaces one)."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "vm_path": {"type": "string", "description": "The file in the VM."},
                    "path": {"type": "string", "description": "The new project file."}
                },
                "required": ["name", "vm_path", "path"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Edit
    }
    /// The file it writes, so the permission policy judges it as it judges `write` to that path.
    fn subject(&self, args: &Value) -> Option<String> {
        args::opt_text(args, "path").map(str::to_string)
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let vms = &self.0;
            let parsed =
                (|| Ok::<_, ToolOutput>((name(args)?, args::path(args, "vm_path")?, args::path(args, "path")?)))();
            let (name, remote, path) = match parsed {
                Ok(p) => p,
                Err(e) => return e,
            };
            let local = betty_tools::paths::resolve(&ctx.cwd, path);
            done(vms, vms.get(name, remote, &local, budget(ctx)).await)
        })
    }
}

/// `vm_run`: a shell command inside a running VM.
pub struct VmRun(pub Arc<Vms>);

/// How long a command may run when the call doesn't say.
const DEFAULT_RUN: Duration = Duration::from_secs(300);

impl Tool for VmRun {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vm_run".into(),
            description: "Run a bash command in a running VM as a user with passwordless sudo. Returns its output \
                          and exit code. Background jobs must send their output to a file."
                .into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "command": {"type": "string"},
                    "timeout": {"type": "integer", "description": "Seconds (default 300)."}
                },
                "required": ["name", "command"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Isolated
    }
    fn subject(&self, args: &Value) -> Option<String> {
        args.get("command").and_then(Value::as_str).map(String::from)
    }
    fn call<'a>(&'a self, args: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let name = match name(args) {
                Ok(n) => n,
                Err(e) => return e,
            };
            let command = match args::text(args, "command") {
                Ok(c) if !c.trim().is_empty() => c,
                Ok(_) => return ToolOutput::err("The \"command\" argument is empty; give the command to run."),
                Err(e) => return e,
            };
            let limit = ctx
                .timeout
                .saturating_sub(Duration::from_secs(25))
                .max(Duration::from_secs(5));
            let timeout = args::opt_u64(args, "timeout")
                .map(Duration::from_secs)
                .unwrap_or(DEFAULT_RUN)
                .clamp(Duration::from_secs(1), limit);
            match self.0.run(name, command, timeout).await {
                Err(e) => ToolOutput::err(self.0.tidy(e)),
                Ok(mut ran) => {
                    // SSH's own complaints can quote the VM's files (its known_hosts, the login key).
                    ran.ssh_error = self.0.tidy(std::mem::take(&mut ran.ssh_error));
                    render(&ran, timeout, ctx.max_output)
                }
            }
        })
    }
}

/// What the model is shown of a command's run.
fn render(ran: &crate::ssh::Ran, timeout: Duration, max_output: usize) -> ToolOutput {
    if ran.code == Some(255) && !ran.ssh_error.is_empty() {
        return ToolOutput::err(format!(
            "The VM couldn't be reached over SSH: {}. If it has only just started, wait a little and try again.",
            clip_middle(&ran.ssh_error, 1000)
        ));
    }
    let mut text = String::new();
    if ran.dropped > 0 {
        text.push_str(&format!("[{} earlier bytes of output dropped]\n", ran.dropped));
    }
    text.push_str(&ran.output);
    if !text.is_empty() && !text.ends_with('\n') {
        text.push('\n');
    }
    let tail = if ran.timed_out {
        format!(
            "[stopped: it ran past the {} second limit; give a longer timeout, or start it in the background with \
             its output sent to a file (nohup cmd > log 2>&1 &) and check on it later]",
            timeout.as_secs()
        )
    } else {
        match ran.code {
            Some(code) => format!("[exit code {code}]"),
            None => "[the command was stopped by a signal]".to_string(),
        }
    };
    let body = clip_middle(&text, max_output.saturating_sub(tail.len() + 1).max(200));
    let out = format!("{body}{tail}");
    if ran.timed_out {
        ToolOutput::err(out)
    } else {
        ToolOutput::ok(out)
    }
}

/// `vm_internet`: plug a running VM's internet card in or out.
pub struct VmInternet(pub Arc<Vms>);

impl Tool for VmInternet {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "vm_internet".into(),
            description: "Turn a running VM's internet access on or off. It starts off.".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string"},
                    "on": {"type": "boolean"}
                },
                "required": ["name", "on"]
            }),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Network
    }
    fn subject(&self, args: &Value) -> Option<String> {
        let name = args.get("name").and_then(Value::as_str)?;
        let on = args::opt_bool(args, "on")?;
        Some(format!("{name} {}", if on { "on" } else { "off" }))
    }
    fn call<'a>(&'a self, args: &'a Value, _ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let name = match name(args) {
                Ok(n) => n,
                Err(e) => return e,
            };
            let Some(on) = args::opt_bool(args, "on") else {
                return ToolOutput::err("The \"on\" argument must be true or false.");
            };
            done(&self.0, self.0.internet(name, on).await)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VmConfig, ssh::Ran};

    fn vms() -> Arc<Vms> {
        Arc::new(Vms::new(VmConfig {
            dir: Some(std::env::temp_dir().join(format!("betty-vm-tools-{}", std::process::id()))),
            ..VmConfig::default()
        }))
    }

    #[test]
    fn the_tools_have_their_kinds_and_subjects() {
        let t = tools(vms());
        let names: Vec<String> = t.iter().map(|t| t.spec().name).collect();
        assert_eq!(names, ["vm", "vm_get", "vm_run", "vm_internet"]);
        assert_eq!(t[0].kind(), ToolKind::Isolated);
        assert_eq!(t[1].kind(), ToolKind::Edit);
        assert_eq!(t[2].kind(), ToolKind::Isolated);
        assert_eq!(t[3].kind(), ToolKind::Network);
        assert!(t.iter().all(|t| t.changes_things()));
        assert_eq!(
            t[0].subject(&json!({"action": "new", "name": "box1"})).as_deref(),
            Some("new box1")
        );
        assert_eq!(
            t[0].subject(&json!({"action": "put", "name": "box1", "path": "in/a.txt"}))
                .as_deref(),
            Some("put box1 in/a.txt")
        );
        // Copying out is judged as a write to the file it makes.
        assert_eq!(
            t[1].subject(&json!({"name": "box1", "vm_path": "/tmp/a", "path": "out/a.txt"}))
                .as_deref(),
            Some("out/a.txt")
        );
        assert_eq!(
            t[2].subject(&json!({"name": "box1", "command": "apt install x"}))
                .as_deref(),
            Some("apt install x")
        );
        assert_eq!(
            t[3].subject(&json!({"name": "box1", "on": true})).as_deref(),
            Some("box1 on")
        );
        assert_eq!(
            t[3].subject(&json!({"name": "box1", "on": "false"})).as_deref(),
            Some("box1 off")
        );
        // Descriptions stay short: they are read before every answer.
        for tool in &t {
            let spec = tool.spec();
            assert!(spec.description.len() < 200, "{}", spec.name);
            assert!(!spec.description.to_lowercase().contains("betty"));
        }
    }

    #[tokio::test]
    async fn bad_calls_say_what_to_fix() {
        let t = tools(vms());
        let ctx = ToolCtx::default();
        let out = t[0].call(&json!({"action": "fly", "name": "box1"}), &ctx).await;
        assert!(out.is_error && out.text.contains("isn't an action"), "{}", out.text);
        let out = t[0].call(&json!({"action": "start"}), &ctx).await;
        assert!(out.is_error && out.text.contains("\"name\""), "{}", out.text);
        let out = t[0].call(&json!({"action": "start", "name": "Bad Name"}), &ctx).await;
        assert!(out.is_error && out.text.contains("usable VM name"), "{}", out.text);
        let out = t[0].call(&json!({"action": "snapshot", "name": "box1"}), &ctx).await;
        assert!(out.is_error && out.text.contains("\"snapshot\""), "{}", out.text);
        let out = t[0]
            .call(
                &json!({"action": "get", "name": "box1", "vm_path": "/a", "path": "a"}),
                &ctx,
            )
            .await;
        assert!(out.is_error && out.text.contains("vm_get"), "{}", out.text);
        let out = t[1].call(&json!({"name": "box1", "path": "a"}), &ctx).await;
        assert!(out.is_error && out.text.contains("\"vm_path\""), "{}", out.text);
        let out = t[1]
            .call(&json!({"name": "nobox", "vm_path": "/a", "path": "a"}), &ctx)
            .await;
        assert!(out.is_error && out.text.contains("no VM named nobox"), "{}", out.text);
        let out = t[2].call(&json!({"name": "box1", "command": "  "}), &ctx).await;
        assert!(out.is_error && out.text.contains("empty"), "{}", out.text);
        let out = t[3].call(&json!({"name": "box1", "on": "maybe"}), &ctx).await;
        assert!(out.is_error && out.text.contains("true or false"), "{}", out.text);
        let out = t[2].call(&json!({"name": "nobox", "command": "ls"}), &ctx).await;
        assert!(out.is_error && out.text.contains("no VM named nobox"), "{}", out.text);
    }

    /// `vm_get` goes through the permission policy as a file write: plan mode refuses it, the default mode asks, the
    /// accept-edits mode lets it through inside the project, and Betty's and git's own folders always ask.
    #[tokio::test]
    async fn copying_out_is_judged_like_writing_a_file() {
        use betty_core::{Approver, Decision, ToolCall};
        use betty_tools::permissions::{Mode, ModeCell, NoOneToApprove, Policy, Rules};
        let project = std::env::temp_dir().join(format!("vm-get-policy-{}", std::process::id()));
        std::fs::create_dir_all(&project).unwrap();
        let t = tools(vms());
        let decide = |mode: Mode, path: &str| {
            let policy = Policy::new(
                ModeCell::new(mode, None),
                Rules::default(),
                &t,
                &project,
                None,
                Arc::new(NoOneToApprove),
            );
            let call = ToolCall::new("c", "vm_get", json!({"name": "box1", "vm_path": "/a", "path": path}));
            async move { policy.decide(&call).await }
        };
        let allowed = |d: &Decision| matches!(d, Decision::Allow);
        assert!(!allowed(&decide(Mode::Plan, "out.txt").await));
        assert!(!allowed(&decide(Mode::Default, "out.txt").await));
        assert!(allowed(&decide(Mode::AcceptEdits, "out.txt").await));
        assert!(!allowed(&decide(Mode::AcceptEdits, ".git/hooks/pre-commit").await));
        assert!(!allowed(&decide(Mode::AcceptEdits, ".betty/settings.toml").await));
        assert!(!allowed(&decide(Mode::AcceptEdits, "/elsewhere/out.txt").await));
        // The isolated tools still run in plan mode.
        let policy = Policy::new(
            ModeCell::new(Mode::Plan, None),
            Rules::default(),
            &t,
            &project,
            None,
            Arc::new(NoOneToApprove),
        );
        let run = ToolCall::new("c", "vm_run", json!({"name": "box1", "command": "ls"}));
        assert!(allowed(&policy.decide(&run).await));
        let _ = std::fs::remove_dir_all(&project);
    }

    fn ran(output: &str, code: Option<i32>, timed_out: bool) -> Ran {
        Ran {
            output: output.into(),
            dropped: 0,
            code,
            timed_out,
            ssh_error: String::new(),
        }
    }

    #[test]
    fn command_output_ends_with_the_exit_code_and_is_bounded() {
        let out = render(&ran("hello\n", Some(0), false), Duration::from_secs(5), 1000);
        assert_eq!(out.text, "hello\n[exit code 0]");
        assert!(!out.is_error);
        let out = render(&ran("partial", None, true), Duration::from_secs(5), 1000);
        assert!(
            out.is_error
                && out
                    .text
                    .starts_with("partial\n[stopped: it ran past the 5 second limit")
        );
        let long = "x".repeat(50_000);
        let out = render(&ran(&long, Some(1), false), Duration::from_secs(5), 2000);
        assert!(out.text.chars().count() <= 2100 && out.text.ends_with("[exit code 1]"));
        let mut failed = ran("", Some(255), false);
        failed.ssh_error = "Connection refused".into();
        let out = render(&failed, Duration::from_secs(5), 1000);
        assert!(out.is_error && out.text.contains("Connection refused"));
    }
}
