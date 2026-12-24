//! What the core tools promise, tried the way a model uses them: by name, with JSON arguments, through the loop's own
//! interface. Nothing here looks inside a tool, so the same tests can judge another version of one.

use betty_core::{
    Agent, Approver, BoxFuture, Cancel, Message, Question, Questioner, Tool, ToolCtx, ToolOutput,
    script::{ScriptCall, ScriptReply, ScriptedModel},
};
use betty_tools::{
    Toolbox, ToolboxOptions,
    permissions::{Answer, ApprovalRequest, Mode, Policy, Prompter, Rules},
    rewind::{Rewind, follow},
    sandbox::SandboxPolicy,
    talk::{PlanAnswer, PlanReviewer},
    toolbox,
};
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let d = std::env::temp_dir().join(format!("betty-core-tools-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        Dir(std::fs::canonicalize(d).unwrap())
    }
    fn write(&self, name: &str, content: impl AsRef<[u8]>) {
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, content).unwrap();
    }
    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.0.join(name)).unwrap()
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
        let _ = std::fs::remove_dir_all(kept(self));
    }
}

/// Where the copies that a rewind needs are kept: beside the folder, not in it.
fn kept(dir: &Dir) -> PathBuf {
    let mut path = dir.0.clone().into_os_string();
    path.push("-kept");
    path.into()
}

/// A person who takes a quarter of an hour over every answer, and keeps what they were asked.
#[derive(Default)]
struct Slow(Mutex<Vec<Question>>);

const AWAY: Duration = Duration::from_secs(900);

impl Questioner for Slow {
    fn ask<'a>(&'a self, q: &'a Question) -> BoxFuture<'a, Option<String>> {
        self.0.lock().unwrap().push(q.clone());
        Box::pin(async {
            tokio::time::sleep(AWAY).await;
            Some("blue".into())
        })
    }
}

impl PlanReviewer for Slow {
    fn review<'a>(&'a self, _plan: &'a str) -> BoxFuture<'a, PlanAnswer> {
        Box::pin(async {
            tokio::time::sleep(AWAY).await;
            PlanAnswer::Go(Mode::AcceptEdits)
        })
    }
}

/// The tools as a session has them, with what they change noted for a rewind.
fn kit_with(dir: &Dir, mode: Mode, person: Arc<Slow>) -> Toolbox {
    let mut k = toolbox(ToolboxOptions {
        project: dir.0.clone(),
        sandbox: SandboxPolicy::for_project(&dir.0),
        sandbox_enabled: false,
        helper: None,
        mode,
        questioner: person.clone(),
        plan_reviewer: person,
        skill_folders: vec![dir.0.join(".betty/skills")],
        git: None,
    });
    let rewind = Rewind::new(&dir.0, &kept(dir), None).unwrap();
    k.tools = follow(&rewind, k.tools);
    k
}

fn kit(dir: &Dir) -> Toolbox {
    kit_with(dir, Mode::Default, Arc::default())
}

async fn call_with(k: &Toolbox, dir: &Dir, name: &str, args: Value, max_output: usize) -> ToolOutput {
    let ctx = ToolCtx {
        cwd: dir.0.clone(),
        turn: 1,
        max_output,
        ..ToolCtx::default()
    };
    let tool = k.tools.iter().find(|t| t.spec().name == name).unwrap();
    let out = tool.call(&args, &ctx).await;
    assert!(
        out.text.chars().count() <= max_output,
        "{name} said more than fits, so the loop would cut it"
    );
    out
}

async fn call(k: &Toolbox, dir: &Dir, name: &str, args: Value) -> ToolOutput {
    call_with(k, dir, name, args, 30_000).await
}

/// Run the loop over real tools with a scripted model, and return the result of each call: whether it is an error,
/// and its text.
async fn run(k: &Toolbox, dir: &Dir, approver: Arc<dyn Approver>, calls: Vec<(&str, Value)>) -> Vec<(bool, String)> {
    let mut replies: Vec<ScriptReply> = calls
        .into_iter()
        .map(|(name, args)| ScriptReply::calls(vec![ScriptCall::new(name, args)]))
        .collect();
    replies.push(ScriptReply::says("done"));
    let mut agent = Agent::new(ScriptedModel::new(replies), "system")
        .with_tools(k.tools.clone())
        .with_approver(approver)
        .with_session_id("t")
        .with_ctx(ToolCtx {
            cwd: dir.0.clone(),
            ..ToolCtx::default()
        });
    agent.turn("go", &Cancel::new()).await.unwrap();
    agent
        .history()
        .iter()
        .filter_map(|m| match m {
            Message::Tool { output, is_error, .. } => Some((*is_error, output.clone())),
            _ => None,
        })
        .collect()
}

fn allow() -> Arc<dyn Approver> {
    Arc::new(betty_core::AllowAll)
}

// ---- Changes land where they were approved ----

/// Says yes, but not before something in the background has turned `at` into a link to `to`.
#[cfg(unix)]
struct Swap {
    at: PathBuf,
    to: PathBuf,
}

#[cfg(unix)]
impl Prompter for Swap {
    fn approve<'a>(&'a self, _r: &'a ApprovalRequest) -> BoxFuture<'a, Answer> {
        let _ = std::fs::remove_dir_all(&self.at);
        let _ = std::fs::remove_file(&self.at);
        std::os::unix::fs::symlink(&self.to, &self.at).unwrap();
        Box::pin(async { Answer::Once })
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn a_change_never_leaves_the_project_after_it_was_approved() {
    for (tool, args) in [
        ("write", json!({"path": "sub/new.txt", "content": "x"})),
        ("write", json!({"path": "sub/deeper/new.txt", "content": "x"})),
        (
            "edit",
            json!({"path": "sub/old.txt", "old_text": "old", "new_text": "x"}),
        ),
    ] {
        for whole_folder in [true, false] {
            let d = Dir::new("swap");
            let project = Dir(d.0.join("project"));
            project.write("sub/old.txt", "old\n");
            d.write("outside/old.txt", "old\n");
            let k = kit(&project);
            let file = project.0.join(args["path"].as_str().unwrap());
            let swap = if whole_folder {
                Swap {
                    at: project.0.join("sub"),
                    to: d.0.join("outside"),
                }
            } else {
                std::fs::create_dir_all(file.parent().unwrap()).unwrap();
                Swap {
                    at: file,
                    to: d.0.join("outside/planted.txt"),
                }
            };
            let policy = Policy::new(
                k.mode.clone(),
                Rules::default(),
                &k.tools,
                &project.0,
                Some(k.sandbox.clone()),
                Arc::new(swap),
            );
            let results = run(
                &k,
                &project,
                Arc::new(policy),
                vec![("read", json!({"path": "sub/old.txt"})), (tool, args.clone())],
            )
            .await;
            assert!(results[1].0, "{tool} {args}: {}", results[1].1);
            assert_eq!(d.read("outside/old.txt"), "old\n");
            assert_eq!(
                std::fs::read_dir(d.0.join("outside")).unwrap().count(),
                1,
                "{tool} {args} made something outside the project"
            );
        }
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_change_through_a_link_that_was_there_all_along_is_judged_by_where_it_leads() {
    let d = Dir::new("link");
    let project = Dir(d.0.join("project"));
    project.write("real/a.txt", "one\n");
    d.write("outside/keep", "");
    std::os::unix::fs::symlink("real", project.0.join("inside")).unwrap();
    std::os::unix::fs::symlink(d.0.join("outside"), project.0.join("out")).unwrap();
    let k = kit_with(&project, Mode::AcceptEdits, Arc::default());
    let policy = Policy::new(
        k.mode.clone(),
        Rules::default(),
        &k.tools,
        &project.0,
        Some(k.sandbox.clone()),
        Arc::new(betty_tools::permissions::NoOneToApprove),
    );
    let results = run(
        &k,
        &project,
        Arc::new(policy),
        vec![
            ("write", json!({"path": "inside/new.txt", "content": "x"})),
            ("write", json!({"path": "out/new.txt", "content": "x"})),
        ],
    )
    .await;
    assert!(!results[0].0, "{}", results[0].1);
    assert_eq!(project.read("real/new.txt"), "x");
    assert!(results[1].0 && results[1].1.contains("approve"), "{}", results[1].1);
    assert!(!d.0.join("outside/new.txt").exists());
}

// ---- read, write and edit ----

#[tokio::test]
async fn a_long_file_is_read_in_pages_that_add_up_to_all_of_it() {
    let d = Dir::new("pages");
    let text: String = (1..=1500).map(|i| format!("line {i} {}\n", "x".repeat(40))).collect();
    d.write("long.txt", &text);
    let k = kit(&d);
    let mut offset = 1;
    let mut seen = Vec::new();
    while offset <= 1500 {
        let page = call(&k, &d, "read", json!({"path": "long.txt", "offset": offset})).await;
        assert!(!page.is_error);
        let numbers: Vec<usize> = page
            .text
            .lines()
            .filter_map(|l| l.split_once('\t')?.0.trim().parse().ok())
            .collect();
        let last = *numbers.last().unwrap();
        if last < 1500 {
            assert!(
                page.text.contains(&format!("to read on, use offset {}", last + 1)),
                "{}",
                &page.text[page.text.len() - 200..]
            );
            let refused = call(&k, &d, "write", json!({"path": "long.txt", "content": "gone"})).await;
            assert!(
                refused.is_error && refused.text.contains("Only part"),
                "{}",
                refused.text
            );
            assert!(refused.text.contains(&format!("lines 1 to {last}")), "{}", refused.text);
        }
        seen.extend(numbers);
        offset = last + 1;
    }
    assert_eq!(seen, (1..=1500).collect::<Vec<_>>());
    assert!(
        !call(&k, &d, "write", json!({"path": "long.txt", "content": "new"}))
            .await
            .is_error
    );
    assert_eq!(d.read("long.txt"), "new");
}

#[tokio::test]
async fn part_of_a_file_is_enough_to_edit_it_but_not_to_replace_it() {
    let d = Dir::new("part");
    d.write("a.txt", "one\ntwo\nthree\nfour\n");
    let k = kit(&d);
    call(&k, &d, "read", json!({"path": "a.txt", "offset": 2, "limit": 2})).await;
    let edit = json!({"path": "a.txt", "old_text": "three", "new_text": "3"});
    assert!(!call(&k, &d, "edit", edit).await.is_error);
    let refused = call(&k, &d, "write", json!({"path": "a.txt", "content": "x"})).await;
    assert!(refused.is_error, "an edit doesn't make up for the lines not read");
    call(&k, &d, "read", json!({"path": "a.txt"})).await;
    assert!(
        !call(&k, &d, "write", json!({"path": "a.txt", "content": "x"}))
            .await
            .is_error
    );
    // What it wrote itself, it knows.
    assert!(
        !call(&k, &d, "write", json!({"path": "a.txt", "content": "y"}))
            .await
            .is_error
    );
}

#[tokio::test]
async fn a_small_context_gets_a_smaller_page() {
    let d = Dir::new("small");
    d.write("a.txt", "some words\n".repeat(1_000));
    d.write("wide.txt", format!("{}\nshort\n", "w".repeat(50_000)));
    let k = kit(&d);
    let page = call_with(&k, &d, "read", json!({"path": "a.txt"}), 2_000).await;
    assert!(page.text.contains("use offset"), "{}", page.text);
    let wide = call_with(&k, &d, "read", json!({"path": "wide.txt"}), 2_000).await;
    assert!(
        wide.text.contains("line cut at") && wide.text.contains("short"),
        "{}",
        wide.text
    );
    let wide = call(&k, &d, "read", json!({"path": "wide.txt"})).await;
    assert!(wide.text.contains("line cut at 2000 characters"));
}

#[tokio::test]
async fn a_folder_is_listed_with_its_folders_first() {
    let d = Dir::new("folder");
    d.write("b.txt", "");
    d.write("a.txt", "");
    d.write("z/inner.txt", "");
    let k = kit(&d);
    let out = call(&k, &d, "read", json!({"path": "."})).await;
    assert_eq!(out.text, ". is a folder with 3 entries:\nz/\na.txt\nb.txt");
}

#[tokio::test]
async fn write_keeps_what_the_model_is_not_shown() {
    let d = Dir::new("keeps");
    d.write("win.txt", "a\r\nb\r\n");
    d.write("mark.cs", "\u{feff}using A;\n");
    d.write("latin.txt", b"caf\xe9\n");
    let k = kit(&d);
    for f in ["win.txt", "mark.cs", "latin.txt"] {
        call(&k, &d, "read", json!({"path": f})).await;
    }
    let out = call(&k, &d, "write", json!({"path": "win.txt", "content": "a\nB\n"})).await;
    assert!(out.text.contains("Windows line ends"), "{}", out.text);
    assert_eq!(d.read("win.txt"), "a\r\nB\r\n");
    call(&k, &d, "write", json!({"path": "mark.cs", "content": "using B;\n"})).await;
    assert_eq!(d.read("mark.cs"), "\u{feff}using B;\n");
    let out = call(
        &k,
        &d,
        "write",
        json!({"path": "latin.txt", "content": "caf\u{fffd}!\n"}),
    )
    .await;
    assert!(out.is_error && out.text.contains("isn't UTF-8"), "{}", out.text);
    assert_eq!(std::fs::read(d.0.join("latin.txt")).unwrap(), b"caf\xe9\n");
}

#[tokio::test]
async fn edit_says_what_the_file_has_when_the_text_nearly_matches() {
    let d = Dir::new("near");
    d.write(
        "a.py",
        "def a():\n    x = 1\n    return x\n\nprint(\u{201c}hi\u{201d})\n",
    );
    let k = kit(&d);
    call(&k, &d, "read", json!({"path": "a.py"})).await;
    let try_edit = |old: &str| {
        call(
            &k,
            &d,
            "edit",
            json!({"path": "a.py", "old_text": old, "new_text": "z"}),
        )
    };

    let spacing = try_edit("\tx = 1\n\treturn x").await;
    assert!(
        spacing.is_error && spacing.text.contains("different spacing"),
        "{}",
        spacing.text
    );
    assert!(
        spacing
            .text
            .contains("From line 2 the file has:\n    x = 1\n    return x"),
        "{}",
        spacing.text
    );
    let quotes = try_edit("print(\"hi\")").await;
    assert!(quotes.text.contains("different quotes"), "{}", quotes.text);
    assert!(
        quotes.text.contains("From line 5") && quotes.text.contains('\u{201c}'),
        "{}",
        quotes.text
    );
    let differs = try_edit("def a():\n    x = 2").await;
    assert!(
        differs.text.contains("first line appears at line 1,"),
        "{}",
        differs.text
    );
    assert!(differs.text.contains("    x = 1\n"), "{}", differs.text);
    let escaped = try_edit("def a():\\n    x = 1").await;
    assert!(escaped.text.contains("two characters"), "{}", escaped.text);
    let absent = try_edit("nowhere").await;
    assert!(absent.text.contains("Read the file again"), "{}", absent.text);
    assert!(
        d.read("a.py").starts_with("def a():\n    x = 1\n"),
        "nothing was changed on a guess"
    );
}

#[tokio::test]
async fn line_numbers_copied_from_read_are_left_out_only_where_they_are_right() {
    let d = Dir::new("numbers");
    let text = "a = 1\nb = 2\na = 1\nb = 2\n";
    d.write("a.py", text);
    d.write("table.tsv", "1\tone\n2\ttwo\n");
    let k = kit(&d);
    for f in ["a.py", "table.tsv"] {
        call(&k, &d, "read", json!({"path": f})).await;
    }
    let wrong = json!({"path": "a.py", "old_text": "     2\ta = 1\n     3\tb = 2", "new_text": "x"});
    assert!(call(&k, &d, "edit", wrong).await.is_error);
    assert_eq!(d.read("a.py"), text);
    // The numbers also say which of the two places is meant.
    let right = json!({"path": "a.py", "old_text": "     3\ta = 1\n     4\tb = 2", "new_text": "     3\ta = 5"});
    let out = call(&k, &d, "edit", right).await;
    assert!(!out.is_error && out.text.contains("line numbers"), "{}", out.text);
    assert_eq!(d.read("a.py"), "a = 1\nb = 2\na = 5\n");
    // Numbers that are the file's own are just text.
    let own = json!({"path": "table.tsv", "old_text": "2\ttwo", "new_text": "2\tdeux"});
    assert!(!call(&k, &d, "edit", own).await.is_error);
    assert_eq!(d.read("table.tsv"), "1\tone\n2\tdeux\n");
}

#[tokio::test]
async fn a_long_change_is_shown_back_by_its_start_and_end() {
    let d = Dir::new("snippet");
    d.write("a.txt", "top\nHERE\nbottom\n");
    let k = kit(&d);
    call(&k, &d, "read", json!({"path": "a.txt"})).await;
    let new: String = (1..=500).map(|i| format!("new {i}\n")).collect();
    let edit = json!({"path": "a.txt", "old_text": "HERE\n", "new_text": new});
    let out = call(&k, &d, "edit", edit).await.text;
    assert!(out.contains("     1\ttop\n     2\tnew 1\n"), "{out}");
    assert!(out.contains("[... 475 more lines of the change ...]"), "{out}");
    assert!(out.contains("   501\tnew 500\n   502\tbottom"), "{out}");
    assert!(out.lines().count() < 35);
}

#[tokio::test]
async fn the_names_other_tools_use_are_understood_everywhere() {
    let d = Dir::new("names");
    d.write("a.txt", "old\n");
    let k = kit(&d);
    let results = run(
        &k,
        &d,
        allow(),
        vec![
            ("read", json!({"file_path": "a.txt"})),
            (
                "edit",
                json!({"file_path": "a.txt", "old_string": "old", "new_string": "new"}),
            ),
            ("write", json!({"filename": "b.txt", "contents": "b"})),
            ("bash", json!({"cmd": "echo hello"})),
            ("todo", json!({"todos": [{"content": "a", "status": "pending"}]})),
            ("grep", json!({"pattern": "new", "output_mode": "files_with_matches"})),
            // The right name wins where both are given.
            ("read", json!({"path": "b.txt", "file_path": "a.txt"})),
        ],
    )
    .await;
    assert!(results.iter().all(|(failed, _)| !failed), "{results:?}");
    assert_eq!((d.read("a.txt"), d.read("b.txt")), ("new\n".into(), "b".into()));
    assert_eq!(results[3].1, "hello");
    assert_eq!(results[4].1, "[ ] a");
    assert_eq!(results[5].1, "a.txt");
    assert!(results[6].1.ends_with("\tb\n"));

    // And a rule about a file holds however the argument is called.
    let rules = Rules {
        deny: vec![betty_tools::permissions::Rule::parse("edit(a.txt)").unwrap()],
        ..Rules::default()
    };
    let policy = Policy::new(
        k.mode.clone(),
        rules,
        &k.tools,
        &d.0,
        Some(k.sandbox.clone()),
        Arc::new(betty_tools::permissions::NoOneToApprove),
    );
    let edit = json!({"file_path": "a.txt", "old_string": "new", "new_string": "x"});
    let results = run(&k, &d, Arc::new(policy), vec![("edit", edit)]).await;
    assert!(results[0].0 && results[0].1.contains("rule"), "{}", results[0].1);
}

// ---- bash and its background commands ----

/// The file a result says all of the output is in.
fn kept_file(text: &str) -> PathBuf {
    let at = text.find("output is in ").expect(text) + "output is in ".len();
    PathBuf::from(text[at..].split(": use").next().unwrap())
}

#[cfg(unix)]
#[tokio::test]
async fn long_output_shows_both_ends_and_all_of_it_is_kept() {
    let d = Dir::new("long");
    let k = kit(&d);
    // About 2 MB, more than is held in memory; the first line is the one that matters.
    let command = "echo 'error: the first cause'; seq 1 300000; echo 'build failed'; exit 2";
    let out = call(&k, &d, "bash", json!({"command": command})).await;
    assert!(out.is_error);
    assert!(
        out.text.ends_with("build failed\n[exit code 2]"),
        "{}",
        &out.text[out.text.len() - 80..]
    );
    let file = kept_file(&out.text);
    let all = std::fs::read_to_string(&file).unwrap();
    assert!(all.starts_with("error: the first cause\n1\n2\n") && all.ends_with("300000\nbuild failed\n"));
    use std::os::unix::fs::PermissionsExt;
    assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600);
    let found = call(&k, &d, "grep", json!({"pattern": "first cause", "path": file.to_str()})).await;
    assert!(found.text.contains(":1:error: the first cause"), "{}", found.text);

    // Output that fits in memory shows its start as well.
    let out = call_with(&k, &d, "bash", json!({"command": "seq 1 5000"}), 4_000)
        .await
        .text;
    assert!(out.starts_with("1\n2\n3\n") && out.ends_with("4999\n5000"), "{out}");
    assert!(out.contains("characters left out here. All of the output is in"));
    assert_eq!(std::fs::read_to_string(kept_file(&out)).unwrap().lines().count(), 5_000);

    let folder = file.parent().unwrap().to_path_buf();
    drop(k);
    assert!(!folder.exists(), "the files go when the session does");
}

#[cfg(unix)]
#[tokio::test]
async fn output_comes_back_in_the_order_it_was_printed_and_as_a_terminal_leaves_it() {
    let d = Dir::new("order");
    let k = kit(&d);
    let command = "for i in 1 2 3; do echo out$i; echo err$i >&2; done";
    let out = call(&k, &d, "bash", json!({"command": command})).await;
    assert_eq!(out.text, "out1\nerr1\nout2\nerr2\nout3\nerr3");
    let command = r"printf '\033[1;31mred\033[0m\n 10%%\r 50%%\r100%%\nwindows\r\n\033]0;title\007end\n'";
    let out = call(&k, &d, "bash", json!({"command": command})).await;
    assert_eq!(out.text, "red\n100%\nwindows\nend");
}

#[cfg(unix)]
#[tokio::test]
async fn a_time_limit_is_kept_as_given() {
    let d = Dir::new("limit");
    let k = kit(&d);
    let start = std::time::Instant::now();
    let out = call(
        &k,
        &d,
        "bash",
        json!({"command": "sleep 2.5; echo ok", "timeout": "30"}),
    )
    .await;
    assert_eq!(out.text, "ok");
    let out = call(
        &k,
        &d,
        "bash",
        json!({"command": "echo so far; sleep 30", "timeout": 1}),
    )
    .await;
    assert!(
        out.is_error && out.text.starts_with("so far\n[stopped after 1 seconds"),
        "{}",
        out.text
    );
    assert!(start.elapsed() < Duration::from_secs(15));
}

/// Wait until the job's own words say it has ended.
#[cfg(unix)]
async fn ended(k: &Toolbox, d: &Dir, id: &str) {
    for _ in 0..200 {
        let list = call(k, d, "bash_output", json!({})).await.text;
        let line = list
            .lines()
            .find(|l| l.starts_with(&format!("{id}: ")))
            .unwrap()
            .to_string();
        if !line.contains("running for") && !line.contains("being stopped") {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("{id} never ended");
}

#[cfg(unix)]
#[tokio::test]
async fn nothing_a_background_command_prints_is_lost() {
    let d = Dir::new("jobs");
    let k = kit(&d);
    for n in [100_000, 300_000] {
        let command = format!("seq 1 {n}");
        let out = call(&k, &d, "bash", json!({"command": command, "background": true})).await;
        let id = out.text.split_whitespace().nth(1).unwrap().to_string();
        ended(&k, &d, &id).await;
        let out = call(&k, &d, "bash_output", json!({"id": id})).await.text;
        assert!(
            out.contains(&format!("{n}\n[{id}: finished with exit code 0]")),
            "{}",
            &out[out.len() - 80..]
        );
        let all = std::fs::read_to_string(kept_file(&out)).unwrap();
        assert_eq!(all.lines().count(), n);
        let again = call(&k, &d, "bash_output", json!({"id": id})).await.text;
        assert!(again.starts_with("(nothing new)"), "{again}");
    }
}

#[cfg(unix)]
#[tokio::test]
async fn jobs_are_listed_in_order_and_found_by_number() {
    let d = Dir::new("list");
    let k = kit(&d);
    assert!(
        call(&k, &d, "bash_output", json!({}))
            .await
            .text
            .contains("No background commands")
    );
    for i in 1..=11 {
        call(
            &k,
            &d,
            "bash",
            json!({"command": format!("echo from {i}"), "background": true}),
        )
        .await;
    }
    let stubborn = json!({"command": "trap '' TERM; echo up; while :; do sleep 0.05; done", "background": true});
    call(&k, &d, "bash", stubborn).await;
    ended(&k, &d, "job11").await;
    let list = call(&k, &d, "bash_output", json!({})).await.text;
    let ids: Vec<&str> = list.lines().map(|l| l.split(':').next().unwrap()).collect();
    let want: Vec<String> = (1..=12).map(|n| format!("job{n}")).collect();
    assert_eq!(ids, want);
    for id in [json!("job2"), json!("2"), json!(2)] {
        let out = call(&k, &d, "bash_output", json!({"id": id})).await;
        assert!(out.text.contains("[job2: finished"), "{}", out.text);
    }
    let missing = call(&k, &d, "bash_output", json!({"id": "job99"})).await;
    assert!(
        missing.is_error && missing.text.contains("without an id lists them"),
        "{}",
        missing.text
    );
    assert!(call(&k, &d, "bash_stop", json!({})).await.is_error);

    tokio::time::sleep(Duration::from_millis(200)).await;
    call(&k, &d, "bash_stop", json!({"id": "job12"})).await;
    let out = call(&k, &d, "bash_output", json!({"id": "job12"})).await.text;
    assert!(out.contains("up\n[job12: being stopped]"), "{out}");
    ended(&k, &d, "job12").await;
}

// ---- The loop around the tools ----

#[cfg(unix)]
#[tokio::test]
async fn the_tests_run_after_every_fix_however_many_it_takes() {
    let d = Dir::new("fixes");
    d.write("n.txt", "0\n");
    let k = kit(&d);
    let check = ("bash", json!({"command": "grep -q 8 n.txt"}));
    let mut calls = vec![("read", json!({"path": "n.txt"}))];
    for i in 0..8 {
        let edit = json!({"path": "n.txt", "old_text": i.to_string(), "new_text": (i + 1).to_string()});
        calls.extend([("edit", edit), check.clone()]);
    }
    let results = run(&k, &d, allow(), calls).await;
    assert_eq!(results.last().unwrap(), &(false, "(no output)".to_string()));
    assert!(
        results.iter().all(|(_, text)| !text.contains("exact call")),
        "{results:?}"
    );

    // The same when the fixes are made by commands: noted, since the loop can't tell, but never refused.
    d.write("n.txt", "0\n");
    let mut calls = Vec::new();
    for i in 0..8 {
        let fix = json!({"command": format!("echo {} > n.txt", i + 1)});
        calls.extend([("bash", fix), check.clone()]);
    }
    let results = run(&k, &d, allow(), calls).await;
    assert!(!results.last().unwrap().0, "{results:?}");

    // With nothing done in between, running it again and again is still stopped.
    let results = run(&k, &d, allow(), vec![("bash", json!({"command": "ls nowhere"})); 6]).await;
    assert!(
        results[2].1.contains("3 times") && results[4].1.contains("skipped"),
        "{results:?}"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn a_job_can_be_looked_at_as_often_as_it_takes() {
    let d = Dir::new("polling");
    let k = kit(&d);
    let mut calls = vec![("bash", json!({"command": "sleep 30", "background": true}))];
    calls.extend(vec![("bash_output", json!({"id": "job1"})); 12]);
    let results = run(&k, &d, allow(), calls).await;
    assert!(
        results[1..].iter().all(|(_, t)| t.contains("[job1: still running")),
        "{results:?}"
    );
    assert!(results.iter().all(|(_, t)| !t.contains("exact call")), "{results:?}");
    k.shell.jobs.stop_all_and_wait().await;
}

#[tokio::test(start_paused = true)]
async fn questions_and_plans_wait_for_a_person_who_is_away() {
    let d = Dir::new("away");
    let person = Arc::new(Slow::default());
    let k = kit_with(&d, Mode::Plan, person.clone());
    let question = json!({"question": "Which?", "options": ["red", "blue"], "multiple": true});
    let results = run(
        &k,
        &d,
        allow(),
        vec![("ask_user", question), ("exit_plan_mode", json!({"plan": "do it"}))],
    )
    .await;
    assert_eq!(results[0], (false, "The user answered: blue".into()));
    assert!(!results[1].0 && results[1].1.contains("approved"), "{}", results[1].1);
    assert_eq!(k.mode.get(), Mode::AcceptEdits);
    let asked = person.0.lock().unwrap()[0].clone();
    assert_eq!(
        (asked.options, asked.multiple),
        (vec!["red".into(), "blue".into()], true)
    );
}

// ---- glob and grep ----

fn files_of(out: &ToolOutput) -> Vec<&str> {
    out.text.lines().collect()
}

#[tokio::test]
async fn glob_lists_the_newest_first_and_says_when_there_are_more() {
    let d = Dir::new("newest");
    for (i, name) in ["old.rs", "new.rs", "middle.rs"].iter().enumerate() {
        d.write(name, "");
        let age = [300, 100, 200][i];
        let time = std::time::SystemTime::now() - Duration::from_secs(age);
        std::fs::File::options()
            .write(true)
            .open(d.0.join(name))
            .unwrap()
            .set_modified(time)
            .unwrap();
    }
    let k = kit(&d);
    let out = call(&k, &d, "glob", json!({"pattern": "*.rs"})).await;
    assert_eq!(files_of(&out), ["new.rs", "middle.rs", "old.rs"]);
    for i in 0..205 {
        d.write(&format!("many/{i}.txt"), "");
    }
    let out = call(&k, &d, "glob", json!({"pattern": "*.txt"})).await;
    assert_eq!(files_of(&out).len(), 201);
    assert!(
        out.text.contains("[205 files match; the newest 200 are shown"),
        "{}",
        out.text
    );
}

#[tokio::test]
async fn glob_takes_whole_paths_and_says_why_it_found_nothing() {
    let d = Dir::new("whole");
    let project = Dir(d.0.join("project"));
    project.write("src/a.rs", "");
    project.write("src/deep/b.rs", "");
    d.write("beside/c.rs", "");
    let k = kit(&project);
    let root = project.0.display();
    let glob = |pattern: String| call(&k, &project, "glob", json!({ "pattern": pattern }));
    let mut found = glob(format!("{root}/src/**/*.rs"))
        .await
        .text
        .lines()
        .map(String::from)
        .collect::<Vec<_>>();
    found.sort();
    assert_eq!(found, ["src/a.rs", "src/deep/b.rs"]);
    assert_eq!(glob(format!("{root}/src/*.rs")).await.text, "src/a.rs");
    assert_eq!(glob(format!("{root}/src/a.rs")).await.text, "src/a.rs");
    assert!(glob("../beside/*.rs".into()).await.text.ends_with("beside/c.rs"));
    let folder = glob("src/deep".into()).await.text;
    assert!(
        folder.contains("src/deep is a folder") && folder.contains("src/deep/**"),
        "{folder}"
    );
    assert!(glob("*.py".into()).await.text.contains(".gitignore"));
    let bad = call(&k, &project, "glob", json!({"pattern": "*.rs", "path": ["src"]})).await;
    assert!(bad.is_error, "a path that can't be read mustn't search everything");
}

#[tokio::test]
async fn grep_marks_every_match_and_keeps_to_one_order() {
    let d = Dir::new("marks");
    d.write("b.txt", "one\nhit 1\nhit 2\nfour\nfive\nsix\nhit 3\n");
    d.write("a.txt", "zero\nhit 9\n");
    let k = kit(&d);
    let out = call(&k, &d, "grep", json!({"pattern": "hit", "context": 1})).await;
    let want = "a.txt-1-zero\na.txt:2:hit 9\n--\nb.txt-1-one\nb.txt:2:hit 1\nb.txt:3:hit 2\nb.txt-4-four\n--\n\
                b.txt-6-six\nb.txt:7:hit 3\n[4 matching lines in 2 files]";
    assert_eq!(out.text, want);
    for i in 0..60 {
        d.write(&format!("m/{i:02}.txt"), "common\n");
    }
    let out = call(
        &k,
        &d,
        "grep",
        json!({"pattern": "common", "output": "files", "limit": "3"}),
    )
    .await;
    assert_eq!(files_of(&out)[..3], ["m/00.txt", "m/01.txt", "m/02.txt"]);
    assert!(out.text.contains("[stopped at 3 results"), "{}", out.text);
    let out = call(&k, &d, "grep", json!({"pattern": "hit", "limit": 2})).await;
    assert_eq!(out.text.matches(":hit").count(), 2, "{}", out.text);
}

#[tokio::test]
async fn grep_counts_and_ignores_case_and_refuses_what_it_does_not_know() {
    let d = Dir::new("counts");
    d.write("a.txt", "Word\nword\nother\n");
    d.write("src/b.rs", "word\n");
    let k = kit(&d);
    let grep = |args: Value| call(&k, &d, "grep", args);
    let out = grep(json!({"pattern": "word", "output": "count", "ignore_case": true})).await;
    assert_eq!(files_of(&out), ["a.txt: 2", "src/b.rs: 1"]);
    let out = grep(json!({"pattern": "word", "output": "count"})).await;
    assert_eq!(files_of(&out), ["a.txt: 1", "src/b.rs: 1"]);
    let whole = format!("{}/src/**", d.0.display());
    let out = grep(json!({"pattern": "word", "output": "files", "glob": whole})).await;
    assert_eq!(files_of(&out), ["src/b.rs"]);
    let out = grep(json!({"pattern": "word", "output": "sideways"})).await;
    assert!(
        out.is_error && out.text.contains("lines, files or count"),
        "{}",
        out.text
    );
    assert!(grep(json!({"pattern": "word", "path": ["a.txt"]})).await.is_error);
}

#[tokio::test]
async fn grep_says_what_it_did_not_search() {
    let d = Dir::new("unsearched");
    d.write("big.log", format!("{}\nneedle\n", "z".repeat(5_000_000)));
    d.write("min.js", format!("{}needle{}", "x".repeat(3_000), "y".repeat(3_000)));
    d.write("two.txt", "one\ntwo\n");
    let k = kit(&d);
    let grep = |args: Value| call(&k, &d, "grep", args);
    let out = grep(json!({"pattern": "needle"})).await.text;
    assert!(out.contains("not searched, being over 4 MB: big.log"), "{out}");
    let line = out.lines().next().unwrap();
    assert!(
        line.starts_with("min.js:1:[...]x") && line.ends_with("y[...]") && line.contains("xneedley"),
        "{line}"
    );
    assert!(line.len() < 600);
    let out = grep(json!({"pattern": "needle", "path": "big.log"})).await.text;
    assert!(out.starts_with("big.log:2:needle"), "{out}");
    let out = grep(json!({"pattern": "absent"})).await.text;
    assert!(
        out.contains("No matches") && out.contains("big.log") && out.contains(".gitignore"),
        "{out}"
    );
    let out = grep(json!({"pattern": "one\\ntwo"})).await.text;
    assert!(out.contains("one at a time"), "{out}");
}

// ---- todo, ask_user, exit_plan_mode and skill ----

#[tokio::test]
async fn todo_reads_a_status_however_it_is_written_and_never_loses_the_list() {
    let d = Dir::new("todo");
    let k = kit(&d);
    let todo = |items: Value| call(&k, &d, "todo", json!({ "items": items }));
    let out = todo(json!([
        {"text": "a", "status": "Done"}, {"text": "b", "status": "COMPLETED"}, {"text": "c", "status": "in-progress"},
        {"content": "d", "status": "not started"}, {"title": "e"}, "f"
    ]))
    .await;
    let want = "[x] a\n[x] b\n[~] c\n[ ] d\n[ ] e\n[ ] f";
    assert_eq!(out.text, want);
    for (bad, why) in [
        (
            json!([{"text": "a", "status": "cancelled"}]),
            "must be pending, in_progress or done",
        ),
        (json!([{"text": "a"}, {"name of step": "b"}]), "Item 2 has no text"),
        (json!("not a list"), "must be a list"),
    ] {
        let out = todo(bad).await;
        assert!(out.is_error && out.text.contains(why), "{}", out.text);
        assert_eq!(k.todo.render(), want, "the list is left as it was");
    }
    assert_eq!(todo(json!(r#"[{"text":"g","status":"done"}]"#)).await.text, "[x] g");
    let busy = json!([{"text": "a", "status": "doing"}, {"text": "b", "status": "active"}]);
    assert!(todo(busy).await.text.contains("more than one item"));
    assert_eq!(todo(json!([])).await.text, "The todo list is empty.");
}

#[tokio::test(start_paused = true)]
async fn the_answers_on_offer_reach_the_person_as_words() {
    let d = Dir::new("options");
    let person = Arc::new(Slow::default());
    let k = kit_with(&d, Mode::Default, person.clone());
    for options in [
        json!([{"label": "Red", "description": "warm"}, {"label": "Blue"}]),
        json!(r#"["Red (warm)", "Blue"]"#),
        json!("Red (warm)\nBlue\n"),
        json!([" Red (warm) ", "", "Blue"]),
    ] {
        call(&k, &d, "ask_user", json!({"question": "Colour?", "options": options})).await;
        let asked = person.0.lock().unwrap().pop().unwrap();
        assert_eq!(asked.options, ["Red (warm)", "Blue"], "{options}");
        assert!(!asked.multiple);
    }
}

#[tokio::test(start_paused = true)]
async fn there_is_no_plan_to_hand_over_outside_plan_mode() {
    let d = Dir::new("noplan");
    let k = kit(&d);
    let out = call(&k, &d, "exit_plan_mode", json!({"plan": "x"})).await;
    assert!(out.is_error && out.text.contains("aren't in plan mode"), "{}", out.text);
    assert_eq!(k.mode.get(), Mode::Default);
}

#[tokio::test]
async fn a_skill_names_its_other_files_and_an_unknown_one_names_the_rest() {
    let d = Dir::new("skill");
    d.write(
        ".betty/skills/notes/SKILL.md",
        "---\nname: notes\ndescription: Notes.\n---\nDo it.\n",
    );
    d.write(".betty/skills/notes/scripts/list.sh", "ls\n");
    let k = kit(&d);
    let out = call(&k, &d, "skill", json!({"name": "NOTES"})).await.text;
    assert!(out.contains("Do it.") && out.contains("scripts/list.sh"), "{out}");
    let out = call(&k, &d, "skill", json!({"name": "nope"})).await;
    assert!(
        out.is_error && out.text.contains("The skills are: notes."),
        "{}",
        out.text
    );
}

#[test]
fn the_tools_stay_short_to_read() {
    let d = Dir::new("short");
    let k = kit(&d);
    let size: usize = k
        .tools
        .iter()
        .map(|t: &Arc<dyn Tool>| t.spec())
        .map(|s| s.description.len() + s.parameters.to_string().len())
        .sum();
    assert!(size < 5_000, "{size} characters are read before every first answer");
}
