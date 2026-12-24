//! Going back to an earlier request puts back what its commands and tools changed, and nothing else.

use betty_core::{BoxFuture, Tool, ToolCtx, ToolKind, ToolOutput, ToolSpec};
use betty_tools::{
    args,
    rewind::{Plan, Rewind, follow},
};
use serde_json::{Value, json};
use std::{
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

/// Stands in for `bash`: a command in the project's folder.
struct Sh;
impl Tool for Sh {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bash".into(),
            description: String::new(),
            parameters: json!({}),
        }
    }
    fn changes_things(&self) -> bool {
        true
    }
    fn kind(&self) -> ToolKind {
        ToolKind::Execute
    }
    fn subject(&self, a: &Value) -> Option<String> {
        args::opt_text(a, "command").map(str::to_string)
    }
    fn call<'a>(&'a self, a: &'a Value, ctx: &'a ToolCtx) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let mut c = tokio::process::Command::new("sh");
            c.args(["-c", a["command"].as_str().unwrap()]).current_dir(&ctx.cwd);
            let out = c.output().await.unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            ToolOutput::ok(String::from_utf8_lossy(&out.stdout))
        })
    }
}

struct Place {
    root: PathBuf,
    rewind: Arc<Rewind>,
    sh: Arc<dyn Tool>,
}

impl Place {
    fn new(name: &str) -> Place {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("rewind-{name}"));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("project")).unwrap();
        // The tests' folder is itself in a repository that ignores it.
        std::fs::create_dir_all(root.join("project/.git")).unwrap();
        Place::again(root)
    }
    /// The same place, as another process would find it.
    fn again(root: PathBuf) -> Place {
        let rewind = Rewind::new(
            &root.join("project"),
            &root.join("data"),
            Some(root.join("log/s.changes")),
        )
        .unwrap();
        let sh = follow(&rewind, vec![Arc::new(Sh)]).remove(0);
        Place { root, rewind, sh }
    }
    fn path(&self, p: &str) -> PathBuf {
        self.root.join("project").join(p)
    }
    fn write(&self, p: &str, text: &str) {
        std::fs::create_dir_all(self.path(p).parent().unwrap()).unwrap();
        std::fs::write(self.path(p), text).unwrap();
    }
    fn read(&self, p: &str) -> Option<String> {
        std::fs::read_to_string(self.path(p)).ok()
    }
    async fn run(&self, turn: u32, command: &str) {
        let ctx = ToolCtx {
            cwd: self.root.join("project"),
            turn,
            ..ToolCtx::default()
        };
        self.sh.call(&json!({ "command": command }), &ctx).await;
    }
}

fn files(p: &Plan) -> Vec<(&str, &str)> {
    p.files.iter().map(|f| (f.path.as_str(), f.how.as_str())).collect()
}

fn left(p: &Plan) -> Vec<&str> {
    p.left.iter().map(|f| f.path.as_str()).collect()
}

#[tokio::test]
async fn what_commands_changed_is_put_back_and_can_be_taken_back_again() {
    let p = Place::new("commands");
    p.write("a.txt", "one\n");
    p.write("gone.txt", "bye\n");
    p.write("run.sh", "echo hi\n");
    p.rewind.request(1, "first");
    p.run(1, "echo two >> a.txt").await;
    p.rewind.request(2, "second");
    p.run(
        2,
        "echo three >> a.txt; rm gone.txt; mkdir -p new/deep; echo x > new/deep/f; ln -s a.txt link; chmod +x run.sh",
    )
    .await;
    p.run(2, "echo four >> a.txt").await;

    let plan = p.rewind.plan(2);
    let expected = vec![
        ("a.txt", "put_back"),
        ("gone.txt", "brought_back"),
        ("link", "removed"),
        ("new/deep/f", "removed"),
        ("run.sh", "put_back"),
    ];
    assert_eq!(files(&plan), expected);
    assert_eq!(
        p.read("a.txt").unwrap(),
        "one\ntwo\nthree\nfour\n",
        "a plan changes nothing"
    );

    assert_eq!(files(&p.rewind.go_back(2)), expected);
    assert_eq!(p.read("a.txt").unwrap(), "one\ntwo\n");
    assert_eq!(p.read("gone.txt").unwrap(), "bye\n");
    assert!(!p.path("new").exists() && !p.path("link").exists());
    let mode = std::fs::metadata(p.path("run.sh")).unwrap().permissions().mode();
    assert_eq!(mode & 0o111, 0);

    let again = p.rewind.forward().unwrap();
    assert_eq!(again.files.len(), 5, "{again:?}");
    assert_eq!(p.read("a.txt").unwrap(), "one\ntwo\nthree\nfour\n");
    assert_eq!(p.read("new/deep/f").unwrap(), "x\n");
    assert!(!p.path("gone.txt").exists());
    assert!(p.rewind.forward().is_none());

    // And the first request can still be gone back to after that.
    p.rewind.go_back(1);
    assert_eq!(p.read("a.txt").unwrap(), "one\n");
}

#[tokio::test]
async fn what_the_person_changed_is_left_alone() {
    let p = Place::new("person");
    for f in ["after.txt", "between.txt", "beside.txt", "model.txt"] {
        p.write(f, "start\n");
    }
    p.rewind.request(1, "go");
    p.run(1, "for f in after between model; do echo model >> $f.txt; done")
        .await;
    p.write("between.txt", "start\nmodel\nperson\n");
    p.run(1, "echo model again >> between.txt").await;
    p.write("after.txt", "start\nmodel\nperson\n");
    p.write("beside.txt", "person\n");
    p.write("mine.txt", "person\n");

    let plan = p.rewind.go_back(1);
    assert_eq!(files(&plan), [("model.txt", "put_back")]);
    assert_eq!(left(&plan), ["after.txt", "between.txt"]);
    assert_eq!(p.read("after.txt").unwrap(), "start\nmodel\nperson\n");
    assert_eq!(p.read("between.txt").unwrap(), "start\nmodel\nperson\nmodel again\n");
    assert_eq!(p.read("beside.txt").unwrap(), "person\n");
    assert_eq!(p.read("mine.txt").unwrap(), "person\n");

    // Neither is something changed after a rewind lost when that is taken back.
    p.write("model.txt", "person\n");
    let plan = p.rewind.forward().unwrap();
    assert_eq!((files(&plan), left(&plan)), (vec![], vec!["model.txt"]));
    assert_eq!(p.read("model.txt").unwrap(), "person\n");
}

#[tokio::test]
async fn a_session_carried_on_still_knows_what_changed() {
    let p = Place::new("resumed");
    p.write("a.txt", "0");
    for (turn, text) in [(1, "one"), (2, "two"), (3, "three")] {
        p.rewind.request(turn, text);
        p.run(turn, &format!("printf {turn} > a.txt")).await;
    }
    // Killed while it was writing the record.
    let record = p.root.join("log/s.changes");
    let mut text = std::fs::read_to_string(&record).unwrap();
    text.push_str("{\"turn\":3,\"did\":{\"chan");
    std::fs::write(&record, text).unwrap();

    // Compaction left the first request out, and the others are numbered anew.
    let p = Place::again(p.root);
    p.rewind.carried_on(&[(1, "two".into()), (2, "three".into())]);
    assert_eq!(files(&p.rewind.plan(1)), [("a.txt", "put_back")]);
    p.rewind.request(3, "four");
    p.run(3, "printf 4 > a.txt").await;
    p.rewind.go_back(2);
    assert_eq!(p.read("a.txt").unwrap(), "2");
    // What went is gone from the record too.
    let p = Place::again(p.root);
    p.rewind.carried_on(&[(1, "two".into())]);
    p.rewind.go_back(1);
    assert_eq!(p.read("a.txt").unwrap(), "1");
}

#[tokio::test]
async fn a_stopped_command_s_changes_are_known() {
    let p = Place::new("stopped");
    p.write("a.txt", "0");
    p.rewind.request(1, "go");
    let _ = tokio::time::timeout(Duration::from_millis(400), p.run(1, "printf 1 > a.txt; sleep 1")).await;
    let plan = p.rewind.go_back(1);
    assert_eq!(files(&plan), [("a.txt", "put_back")]);
    assert_eq!(p.read("a.txt").unwrap(), "0");
}

#[tokio::test]
async fn nothing_is_written_through_a_link_or_over_what_no_copy_was_kept_of() {
    let p = Place::new("careful");
    p.write("dir/a.txt", "0");
    p.write("ignored.log", "0");
    p.write(".gitignore", "*.log\n");
    let outside = p.root.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    p.rewind.request(1, "go");
    p.run(1, "printf 1 > dir/a.txt; printf 1 > ignored.log; truncate -s 21M big")
        .await;
    // The folder is moved away and a link left in its place, to a file with the very same content.
    std::fs::write(outside.join("a.txt"), "1").unwrap();
    std::fs::remove_dir_all(p.path("dir")).unwrap();
    std::os::unix::fs::symlink(&outside, p.path("dir")).unwrap();
    let plan = p.rewind.go_back(1);
    assert!(plan.files.is_empty(), "{plan:?}");
    assert_eq!(left(&plan), ["big", "dir/a.txt"]);
    assert!(plan.cannot[0].contains("git ignores"), "{plan:?}");
    assert_eq!(std::fs::read_to_string(outside.join("a.txt")).unwrap(), "1");
    assert_eq!(p.read("ignored.log").unwrap(), "1");
    assert!(p.path("big").exists());
}

#[tokio::test]
async fn a_folder_with_too_many_files_isn_t_copied() {
    let p = Place::new("many");
    std::fs::create_dir_all(p.path("many")).unwrap();
    for i in 0..20_001 {
        std::fs::write(p.path("many").join(i.to_string()), "").unwrap();
    }
    p.rewind.request(1, "go");
    p.run(1, "printf 1 > a.txt").await;
    let plan = p.rewind.go_back(1);
    assert!(plan.files.is_empty() && plan.cannot[0].contains("too much"), "{plan:?}");
    assert!(p.path("a.txt").exists());
    // Only the mark that says when it was last tidied, if anything.
    let project = std::fs::read_dir(p.root.join("data/rewind"))
        .unwrap()
        .flatten()
        .next()
        .unwrap();
    assert!(std::fs::read_dir(project.path()).unwrap().count() <= 1);
}

#[tokio::test]
async fn copies_are_the_person_s_alone_and_those_of_an_unsaved_session_go() {
    let p = Place::new("private");
    p.write("a.txt", "0");
    let data = p.root.join("data");
    let unsaved = Rewind::new(&p.path(""), &data, None).unwrap();
    let sh = follow(&unsaved, vec![Arc::new(Sh) as Arc<dyn Tool>]).remove(0);
    let ctx = ToolCtx {
        cwd: p.path(""),
        turn: 1,
        ..ToolCtx::default()
    };
    sh.call(&json!({"command": "printf 1 > a.txt"}), &ctx).await;
    let stores = |of: &Path| {
        std::fs::read_dir(of)
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().starts_with("unsaved"))
            .count()
    };
    let mode = std::fs::metadata(data.join("rewind")).unwrap().permissions().mode();
    assert_eq!((mode & 0o777, stores(&data.join("rewind"))), (0o700, 1));
    unsaved.go_back(1);
    assert_eq!(p.read("a.txt").unwrap(), "0");
    unsaved.end();
    assert_eq!(stores(&data.join("rewind")), 0);
}
