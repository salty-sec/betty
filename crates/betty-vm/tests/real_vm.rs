//! A whole VM's life, with real QEMU and a real Ubuntu image: make it, run commands, take a picture of its screen,
//! copy files in and out, snapshot and revert it (running and stopped), switch its internet, stop it and delete it.
//!
//! It needs QEMU, `qemu-img`, `ssh` and `ssh-keygen`, takes a while (minutes with KVM, a quarter of an hour or more
//! without), and downloads about 600 MB the first time, so it runs only when asked:
//!
//! ```text
//! BETTY_VM_TEST_IMAGE=download cargo test -p betty-vm --test real_vm -- --nocapture
//! BETTY_VM_TEST_IMAGE=/path/to/noble-server-cloudimg-amd64.img cargo test -p betty-vm --test real_vm -- --nocapture
//! ```
//!
//! `download` uses the default Ubuntu image (downloaded and checked the usual way); a path uses that image file.
//! `BETTY_VM_TEST_DIR` chooses where the VMs (and the downloaded image) are kept, so a second run can reuse the
//! download; by default a folder under the system's temporary folder is used.

use betty_core::{Tool, ToolCtx, ToolOutput};
use betty_vm::{VmConfig, Vms, tools};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};

fn ctx(project: &std::path::Path) -> ToolCtx {
    ToolCtx {
        cwd: project.to_path_buf(),
        timeout: Duration::from_secs(40 * 60),
        ..ToolCtx::default()
    }
}

async fn call(tool: &Arc<dyn Tool>, args: Value, ctx: &ToolCtx) -> ToolOutput {
    let started = std::time::Instant::now();
    let out = tool.call(&args, ctx).await;
    println!(
        "--- {} {args} ({:.0} s, error: {})\n{}\n",
        tool.spec().name,
        started.elapsed().as_secs_f64(),
        out.is_error,
        out.text
    );
    out
}

/// Switches the test's VM off if the test fails part way, so no VM is left running.
struct Cleanup(PathBuf);

impl Drop for Cleanup {
    fn drop(&mut self) {
        betty_vm::qemu::kill(&betty_vm::qemu::VmFiles { dir: self.0.clone() });
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_vm_from_start_to_finish() {
    let Ok(image) = std::env::var("BETTY_VM_TEST_IMAGE") else {
        println!("Skipped: set BETTY_VM_TEST_IMAGE to \"download\" or an image file to run a real VM.");
        return;
    };
    let base = std::env::var_os("BETTY_VM_TEST_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::temp_dir().join("betty-vm-real-test"));
    let project = base.join("project");
    let _ = std::fs::remove_dir_all(&project);
    std::fs::create_dir_all(&project).unwrap();
    let vms = Arc::new(Vms::new(VmConfig {
        project: project.clone(),
        dir: Some(base.join("vms")),
        image: (image != "download").then_some(image),
        ..VmConfig::default()
    }));
    let t = tools(vms.clone());
    let (vm, get, run, net) = (&t[0], &t[1], &t[2], &t[3]);
    let ctx = ctx(&project);
    let name = "realtest";
    let _ = vms.delete(name).await;
    let _cleanup = Cleanup(base.join("vms").join(name));

    let out = call(vm, json!({"action": "new", "name": name}), &ctx).await;
    assert!(!out.is_error && out.text.contains("answers SSH"), "{}", out.text);

    let out = call(
        run,
        json!({"name": name, "command": "uname -a; whoami; sudo -n true && echo SUDO-OK"}),
        &ctx,
    )
    .await;
    assert!(out.text.contains("Linux") && out.text.contains(name), "{}", out.text);
    assert!(
        out.text.contains("SUDO-OK") && out.text.ends_with("[exit code 0]"),
        "{}",
        out.text
    );

    let out = call(
        run,
        json!({"name": name, "command": "echo to-stderr >&2; exit 3"}),
        &ctx,
    )
    .await;
    assert!(
        out.text.contains("to-stderr") && out.text.ends_with("[exit code 3]"),
        "{}",
        out.text
    );

    let out = call(run, json!({"name": name, "command": "sleep 30", "timeout": 3}), &ctx).await;
    assert!(out.is_error && out.text.contains("limit"), "{}", out.text);

    // The internet is off: no default route at all.
    let out = call(run, json!({"name": name, "command": "ip route; ip -br addr"}), &ctx).await;
    assert!(!out.text.contains("default"), "{}", out.text);

    let out = call(net, json!({"name": name, "on": true}), &ctx).await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(
        run,
        json!({"name": name, "command": "for i in $(seq 30); do ip route | grep -q default && break; sleep 1; done; \
                ip route; timeout 10 getent hosts ubuntu.com && echo DNS-OK || echo DNS-FAILED"}),
        &ctx,
    )
    .await;
    assert!(out.text.contains("default via"), "{}", out.text);
    let out = call(net, json!({"name": name, "on": false}), &ctx).await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(
        run,
        json!({"name": name, "command": "for i in $(seq 30); do ip route | grep -q default || break; sleep 1; done; \
                ip route"}),
        &ctx,
    )
    .await;
    assert!(!out.text.contains("default"), "{}", out.text);

    let out = call(vm, json!({"action": "screen", "name": name}), &ctx).await;
    assert!(!out.is_error && out.images.len() == 1, "{}", out.text);
    use base64::Engine as _;
    let png = base64::engine::general_purpose::STANDARD
        .decode(&out.images[0].data)
        .unwrap();
    assert_eq!(&png[1..4], b"PNG");
    std::fs::write(base.join("screen.png"), &png).unwrap();

    // Files in and out.
    std::fs::write(project.join("in.txt"), "hello from the host\n").unwrap();
    let out = call(
        vm,
        json!({"action": "put", "name": name, "path": "in.txt", "vm_path": "dir/in.txt"}),
        &ctx,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(
        run,
        json!({"name": name, "command": "cat dir/in.txt | tr a-z A-Z > out.txt"}),
        &ctx,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(
        get,
        json!({"name": name, "vm_path": "out.txt", "path": "got/out.txt"}),
        &ctx,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    assert_eq!(
        std::fs::read_to_string(project.join("got/out.txt")).unwrap(),
        "HELLO FROM THE HOST\n"
    );
    let out = call(get, json!({"name": name, "vm_path": "out.txt", "path": "in.txt"}), &ctx).await;
    assert!(out.is_error && out.text.contains("already exists"), "{}", out.text);
    let out = call(
        get,
        json!({"name": name, "vm_path": "out.txt", "path": ".git/hooks/pre-commit"}),
        &ctx,
    )
    .await;
    assert!(out.is_error && out.text.contains("never copied into"), "{}", out.text);
    assert!(!project.join(".git").exists());
    let out = call(
        vm,
        json!({"action": "put", "name": name, "path": "/etc/hostname", "vm_path": "x"}),
        &ctx,
    )
    .await;
    assert!(out.is_error && out.text.contains("outside the project"), "{}", out.text);

    // A snapshot of the running VM, then a change, then back.
    let out = call(
        vm,
        json!({"action": "snapshot", "name": name, "snapshot": "clean"}),
        &ctx,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    // A job left running in the background doesn't hold the call open, and keeps running.
    let started = std::time::Instant::now();
    let out = call(
        run,
        json!({"name": name, "command": "touch marker && sleep 1000 >/dev/null 2>&1 &"}),
        &ctx,
    )
    .await;
    assert!(
        !out.is_error && started.elapsed() < Duration::from_secs(60),
        "{}",
        out.text
    );
    let out = call(run, json!({"name": name, "command": "pgrep -c -x sleep"}), &ctx).await;
    assert!(out.text.starts_with('1'), "{}", out.text);
    let out = call(vm, json!({"action": "revert", "name": name, "snapshot": "clean"}), &ctx).await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(
        run,
        json!({"name": name, "command": "ls marker; pgrep -c -x sleep"}),
        &ctx,
    )
    .await;
    assert!(out.text.contains("No such file"), "{}", out.text);

    let out = call(vm, json!({"action": "stop", "name": name}), &ctx).await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(vm, json!({"action": "list"}), &ctx).await;
    assert!(
        out.text.contains(&format!("{name}: stopped")) && out.text.contains("clean"),
        "{}",
        out.text
    );

    // A snapshot of the stopped VM's disk, a change after starting, and back again while it runs (a restart).
    let out = call(
        vm,
        json!({"action": "snapshot", "name": name, "snapshot": "cold"}),
        &ctx,
    )
    .await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(vm, json!({"action": "start", "name": name}), &ctx).await;
    assert!(!out.is_error && out.text.contains("answers SSH"), "{}", out.text);
    call(run, json!({"name": name, "command": "touch marker2 && sync"}), &ctx).await;
    let out = call(vm, json!({"action": "revert", "name": name, "snapshot": "cold"}), &ctx).await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(run, json!({"name": name, "command": "ls marker2"}), &ctx).await;
    assert!(out.text.contains("No such file"), "{}", out.text);

    // The end of the session shuts down the VMs it started.
    vms.stop_all().await;
    let out = call(vm, json!({"action": "list", "name": name}), &ctx).await;
    assert!(out.text.contains(&format!("{name}: stopped")), "{}", out.text);

    let out = call(vm, json!({"action": "delete", "name": name}), &ctx).await;
    assert!(!out.is_error, "{}", out.text);
    let out = call(vm, json!({"action": "list"}), &ctx).await;
    assert!(!out.text.contains(name), "{}", out.text);
}
