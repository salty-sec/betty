//! The git tool, how a folder stands, and worktrees, with the real git in folders of their own.

use betty_core::{Tool, ToolCtx};
use betty_tools::{
    git::{self, Git},
    git_tool::GitTool,
    sandbox::{Sandbox, SandboxPolicy},
    worktrees,
};
use serde_json::json;
use std::{
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, Once},
};

/// A repository with one commit, in a folder of its own.
struct Repo {
    top: PathBuf,
}

/// Worktrees go to the data folder and the person's git settings come from their home, so the tests have their own of
/// both, set before the first test starts anything.
fn own_folders() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("git-home");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("gitconfig"),
            "[user]\nname = Sam\nemail = sam@example.com\n[init]\ndefaultBranch = main\n",
        )
        .unwrap();
        // Cargo gives each test program a process of its own, and nothing else has started a thread that reads these.
        // SAFETY is the caller's: `unsafe` is forbidden here, so the variables are set by running the tests again.
        if std::env::var_os("BETTY_GIT_TESTS").is_none() {
            let status = Command::new(std::env::current_exe().unwrap())
                .args(std::env::args_os().skip(1))
                .env("BETTY_GIT_TESTS", "1")
                .env("XDG_DATA_HOME", root.join("data"))
                .env("GIT_CONFIG_GLOBAL", root.join("gitconfig"))
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .status()
                .unwrap();
            std::process::exit(status.code().unwrap_or(1));
        }
    });
}

impl Repo {
    fn empty(name: &str) -> Repo {
        own_folders();
        let top = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("git-{name}"));
        let _ = std::fs::remove_dir_all(&top);
        std::fs::create_dir_all(&top).unwrap();
        Repo { top }
    }
    fn new(name: &str) -> Repo {
        let r = Repo::empty(name);
        r.git(&["init", "-q"]);
        r.write("a.txt", "one\ntwo\nthree\n");
        r.write("b.txt", "bee\n");
        r.git(&["add", "-A"]);
        r.git(&["commit", "-qm", "Start"]);
        r
    }
    fn git(&self, args: &[&str]) -> String {
        git_in(&self.top, args)
    }
    fn write(&self, path: &str, text: &str) {
        let p = self.top.join(path);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(p, text).unwrap();
    }
    fn read(&self, path: &str) -> String {
        std::fs::read_to_string(self.top.join(path)).unwrap()
    }
    async fn found(&self) -> Git {
        Git::find(&self.top).await.unwrap().unwrap()
    }
    fn sandbox(&self) -> Arc<Sandbox> {
        Arc::new(Sandbox::new(SandboxPolicy::for_project(&self.top), None, false))
    }
    async fn tool(&self) -> GitTool {
        let known = Git::find(&self.top).await.unwrap().map(|g| g.common);
        GitTool::new(self.sandbox(), known)
    }
    async fn run(&self, tool: &GitTool, command: &str) -> Result<String, String> {
        let ctx = ToolCtx {
            cwd: self.top.clone(),
            ..ToolCtx::default()
        };
        let out = tool.call(&json!({ "command": command }), &ctx).await;
        if out.is_error { Err(out.text) } else { Ok(out.text) }
    }
    fn hook(&self, name: &str, script: &str) {
        use std::os::unix::fs::PermissionsExt;
        let p = self.top.join(".git/hooks").join(name);
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn git_in(folder: &Path, args: &[&str]) -> String {
    let out = Command::new("git").current_dir(folder).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).trim_end().to_string()
}

#[tokio::test]
async fn a_folder_s_state_shows_everything_that_changed_and_touches_nothing() {
    let r = Repo::new("state");
    r.write("a.txt", "one\n2\nthree\nfour\n");
    std::fs::remove_file(r.top.join("b.txt")).unwrap();
    r.write("new dir/c d.txt", "x\ny\n");
    r.write("é.bin", "\0\0\0");
    let before = std::fs::read(r.top.join(".git/index")).unwrap();
    let s = git::state(&r.found().await, None, true).await.unwrap();
    assert_eq!(std::fs::read(r.top.join(".git/index")).unwrap(), before);
    assert_eq!(s.branch.as_deref(), Some("main"));
    assert_eq!(s.uncommitted, 4);
    let of = |p: &str| {
        s.files
            .iter()
            .find(|f| f.path == p)
            .unwrap_or_else(|| panic!("{p}: {s:?}"))
    };
    assert_eq!(
        (of("a.txt").how, of("a.txt").added, of("a.txt").removed),
        ("changed", 2, 1)
    );
    assert_eq!((of("b.txt").how, of("b.txt").removed), ("deleted", 1));
    assert_eq!((of("new dir/c d.txt").how, of("new dir/c d.txt").added), ("added", 2));
    assert!(of("é.bin").binary && of("é.bin").patch.is_none());
    assert!(of("a.txt").patch.as_ref().unwrap().contains("\n-two\n+2\n"));
    assert!(of("new dir/c d.txt").patch.as_ref().unwrap().ends_with("+x\n+y"));
}

#[tokio::test]
async fn a_repository_without_a_commit_has_a_state_too() {
    let r = Repo::empty("unborn");
    r.git(&["init", "-q"]);
    r.write("a.txt", "one\n");
    let s = git::state(&r.found().await, None, false).await.unwrap();
    assert_eq!((s.head.as_deref(), s.files.len(), s.files[0].how), (None, 1, "added"));
}

#[tokio::test]
async fn looking_runs_nothing_that_the_repository_names() {
    let r = Repo::new("traps");
    let trap = r.top.join("sprung");
    let spring = format!("touch {}; cat", trap.display());
    r.git(&["config", "core.fsmonitor", &spring]);
    r.git(&["config", "filter.trap.clean", &spring]);
    r.git(&["config", "filter.trap.smudge", &spring]);
    r.git(&["config", "diff.external", &spring]);
    r.git(&["config", "diff.trap.textconv", &spring]);
    r.hook("post-index-change", &spring);
    // Everything above springs when git is used the ordinary way; make sure of that, and then of the opposite.
    r.write(".gitattributes", "*.txt filter=trap diff=trap\n");
    r.write("a.txt", "changed\n");
    let _ = Command::new("git").current_dir(&r.top).args(["diff"]).output();
    assert!(trap.exists(), "the traps are set");
    std::fs::remove_file(&trap).unwrap();
    let repo = r.found().await;
    let s = git::state(&repo, None, true).await.unwrap();
    assert!(s.files.iter().any(|f| f.path == "a.txt"));
    repo.uncommitted().await;
    git::commits(&repo, "HEAD").await;
    assert!(!trap.exists(), "looking ran something");
}

#[tokio::test]
async fn the_tool_commits_switches_and_merges() {
    let r = Repo::new("tool");
    let t = r.tool().await;
    r.write("a.txt", "one\ntwo\nthree\nfour\n");
    let said = r
        .run(&t, "git switch -c topic && add -A && commit -m 'Add four'")
        .await
        .unwrap();
    assert!(said.contains("$ git add -A") && said.contains("Add four"), "{said}");
    assert_eq!(r.git(&["log", "-1", "--format=%s %an"]), "Add four Sam");
    let said = r.run(&t, "switch main && merge topic").await.unwrap();
    assert!(said.contains("Fast-forward"), "{said}");
    assert!(r.run(&t, "status -s").await.unwrap().contains("nothing to show"));
    // The first that fails stops the rest.
    let said = r
        .run(&t, "switch nowhere && commit --allow-empty -m no")
        .await
        .unwrap_err();
    assert!(said.contains("exit code"), "{said}");
    assert_eq!(r.git(&["log", "-1", "--format=%s"]), "Add four");
    // And nothing runs when one of them isn't allowed.
    let said = r.run(&t, "switch topic && config core.pager x").await.unwrap_err();
    assert!(said.contains("Nothing ran"), "{said}");
    assert_eq!(r.git(&["branch", "--show-current"]), "main");
}

#[tokio::test]
async fn a_conflict_says_how_it_is_settled() {
    let r = Repo::new("conflict");
    let t = r.tool().await;
    r.run(&t, "switch -c topic").await.unwrap();
    r.write("a.txt", "ONE\ntwo\nthree\n");
    r.run(&t, "commit -am 'Loud'").await.unwrap();
    r.run(&t, "switch main").await.unwrap();
    r.write("a.txt", "uno\ntwo\nthree\n");
    r.run(&t, "commit -am 'Spanish'").await.unwrap();
    let said = r.run(&t, "merge topic").await.unwrap_err();
    assert!(
        said.contains("CONFLICT") && said.contains("--abort goes back"),
        "{said}"
    );
    assert_eq!(
        git::state(&r.found().await, None, false).await.unwrap().unfinished,
        Some("merge")
    );
    r.write("a.txt", "UNO\ntwo\nthree\n");
    r.run(&t, "add -A && commit -m 'Both'").await.unwrap();
    assert_eq!(r.found().await.unfinished(), None);
}

#[tokio::test]
async fn hooks_dont_run_but_the_check_before_a_commit_does() {
    let r = Repo::new("hooks");
    let t = r.tool().await;
    r.hook(
        "pre-commit",
        "grep -q bad a.txt && { echo 'a.txt is bad'; exit 1; }; exit 0",
    );
    r.hook("post-commit", "touch ran");
    r.write("a.txt", "bad\n");
    let said = r.run(&t, "commit -am 'Nope'").await.unwrap_err();
    assert!(said.contains("a.txt is bad"), "{said}");
    assert_eq!(r.git(&["log", "-1", "--format=%s"]), "Start");
    r.write("a.txt", "good\n");
    let said = r.run(&t, "commit -am 'Yes'").await.unwrap();
    assert!(said.contains("wasn't run") && said.contains("post-commit"), "{said}");
    assert!(!r.top.join("ran").exists());
    // The person can say to leave the check out, as with git itself.
    r.write("a.txt", "bad\n");
    r.run(&t, "commit --no-verify -am 'Anyway'").await.unwrap();
}

#[tokio::test]
async fn a_repository_made_along_the_way_is_used_only_when_it_is_harmless() {
    own_folders();
    // In a folder below no other repository, or git would find that one.
    let top = std::env::temp_dir().join(format!("betty-git-made-{}", std::process::id()));
    std::fs::create_dir_all(&top).unwrap();
    let r = Repo { top };
    let t = r.tool().await;
    r.write("a.txt", "x\n");
    assert!(r.run(&t, "add -A").await.unwrap_err().contains("git init"));
    r.run(&t, "init && add -A && commit -m First").await.unwrap();
    assert_eq!(r.git(&["log", "-1", "--format=%s"]), "First");
    std::fs::remove_dir_all(r.top.join(".git")).unwrap();

    // Now one that a command made, first plain and then with a program in its settings.
    let t = GitTool::new(r.sandbox(), None);
    r.git(&["init", "-q"]);
    r.run(&t, "add -A && commit -m Second").await.unwrap();
    r.git(&["config", "filter.x.clean", "touch pwned"]);
    let said = r.run(&t, "add -A").await.unwrap_err();
    assert!(said.contains("filter.x.clean"), "{said}");
    std::fs::remove_dir_all(&r.top).unwrap();
}

#[tokio::test]
async fn work_in_a_worktree_stays_apart_until_it_is_brought_in() {
    let r = Repo::new("apart");
    r.write("b.txt", "not committed\n");
    let o = worktrees::open(&r.top, Some("Fix the parser")).await.unwrap();
    let w = &o.worktree;
    assert!(o.new && o.left == 1, "{o:?}");
    assert_eq!(
        (w.name.as_str(), w.branch.as_str(), w.from.as_deref()),
        ("fix-the-parser", "agent/fix-the-parser", Some("main"))
    );
    assert_eq!(std::fs::read_to_string(w.path.join("b.txt")).unwrap(), "bee\n");
    assert_eq!(worktrees::holding(&w.path.join("deeper")).as_ref(), Some(w));
    assert_eq!(worktrees::holding(&r.top), None);
    // The same name opens the same one.
    assert!(!worktrees::open(&r.top, Some("fix-the-parser")).await.unwrap().new);

    std::fs::write(w.path.join("a.txt"), "one\ntwo\nthree\nfour\n").unwrap();
    git_in(&w.path, &["commit", "-qam", "Add four"]);
    std::fs::write(w.path.join("new.txt"), "n\n").unwrap();
    assert_eq!(r.read("a.txt"), "one\ntwo\nthree\n");
    let s = worktrees::standing(w, true).await.unwrap();
    assert_eq!((s.commits.len(), s.uncommitted, s.files.len()), (1, 1, 2));
    assert!(s.files.iter().find(|f| f.path == "a.txt").unwrap().committed);
    assert!(!s.files.iter().find(|f| f.path == "new.txt").unwrap().committed);
    assert!(!worktrees::tidy(w).await, "there is work in it");

    let sandbox = r.sandbox();
    let stuck = worktrees::bring(w, None, &sandbox).await.unwrap_err();
    assert!(stuck.why.contains("needs a message"), "{stuck:?}");
    let b = worktrees::bring(w, Some("Add a file"), &sandbox).await.unwrap();
    assert_eq!((b.into.as_str(), b.commits), ("main", 2));
    assert_eq!(r.read("a.txt"), "one\ntwo\nthree\nfour\n");
    assert_eq!(r.read("new.txt"), "n\n");
    assert_eq!(
        r.read("b.txt"),
        "not committed\n",
        "the person's own change is still there"
    );
    assert!(worktrees::standing(w, false).await.unwrap().files.is_empty());
    assert!(
        worktrees::bring(w, None, &sandbox)
            .await
            .unwrap_err()
            .why
            .contains("has all of it")
    );

    let w = worktrees::named(&r.top, Some("fix-the-parser")).await.unwrap();
    assert!(worktrees::tidy(&w).await);
    assert!(!w.path.exists());
    assert_eq!(r.git(&["branch", "--list", "agent/*"]), "");
}

#[tokio::test]
async fn bringing_work_in_never_touches_what_the_person_changed() {
    let r = Repo::new("theirs");
    let sandbox = r.sandbox();
    let w = worktrees::open(&r.top, Some("x")).await.unwrap().worktree;
    std::fs::write(w.path.join("a.txt"), "ONE\ntwo\nthree\n").unwrap();
    std::fs::write(w.path.join("c.txt"), "theirs\n").unwrap();

    // Not committed, in a file the work changes too.
    r.write("a.txt", "one\ntwo\nmine\n");
    let stuck = worktrees::bring(&w, Some("Loud"), &sandbox).await.unwrap_err();
    assert!(stuck.why.contains("changes of your own in a.txt"), "{stuck:?}");
    assert_eq!(r.read("a.txt"), "one\ntwo\nmine\n");
    r.git(&["checkout", "-q", "a.txt"]);
    // A new file of theirs that git doesn't know yet.
    r.write("c.txt", "mine\n");
    let stuck = worktrees::bring(&w, None, &sandbox).await.unwrap_err();
    assert!(stuck.why.contains("c.txt"), "{stuck:?}");
    assert_eq!(r.read("c.txt"), "mine\n");
    std::fs::remove_file(r.top.join("c.txt")).unwrap();
    // Committed, in the same line.
    r.write("a.txt", "uno\ntwo\nthree\n");
    r.git(&["commit", "-qam", "Spanish"]);
    let stuck = worktrees::bring(&w, None, &sandbox).await.unwrap_err();
    assert_eq!(
        (stuck.conflicts.as_slice(), stuck.into.as_deref()),
        (&["a.txt".to_string()][..], Some("main"))
    );
    assert_eq!(r.read("a.txt"), "uno\ntwo\nthree\n");
    assert_eq!(r.found().await.unfinished(), None);
    assert_eq!(r.git(&["status", "--porcelain"]), "");
    // Settled in the worktree, it goes in.
    let _ = Command::new("git")
        .current_dir(&w.path)
        .args(["merge", "main"])
        .output()
        .unwrap();
    std::fs::write(w.path.join("a.txt"), "UNO\ntwo\nthree\n").unwrap();
    let stuck = worktrees::bring(&w, Some("Both"), &sandbox).await.unwrap_err();
    assert!(stuck.why.contains("stopped partway in the worktree"), "{stuck:?}");
    let repo = Git::find(&w.path).await.unwrap().unwrap();
    assert!(
        git::commit(&repo, "Both", &sandbox)
            .await
            .unwrap_err()
            .contains("isn't settled")
    );
    git_in(&w.path, &["commit", "-qam", "Both"]);
    worktrees::bring(&w, None, &sandbox).await.unwrap();
    assert_eq!(r.read("a.txt"), "UNO\ntwo\nthree\n");
}

#[tokio::test]
async fn a_worktree_brings_the_ignored_files_it_is_told_to_and_goes_when_nothing_was_done() {
    let r = Repo::new("along");
    r.write(".gitignore", ".env\nbuild/\n");
    r.write(".worktreeinclude", ".env\nb.txt\n");
    r.git(&["add", "-A"]);
    r.git(&["commit", "-qm", "Ignore"]);
    r.write(".env", "KEY=1\n");
    r.write("build/out", "o\n");
    r.write("sub/x.txt", "x\n");
    let o = worktrees::open(&r.top.join("sub"), None).await.unwrap();
    assert_eq!(o.copied, 1, "only what is ignored");
    let w = &o.worktree;
    assert_eq!(o.folder, w.path.join("sub"));
    assert_eq!(std::fs::read_to_string(w.path.join(".env")).unwrap(), "KEY=1\n");
    assert!(!w.path.join("build").exists());
    assert_eq!(worktrees::list(&r.top).await.unwrap().len(), 1);
    // Something written where git doesn't look is work as well.
    std::fs::create_dir_all(w.path.join("build")).unwrap();
    std::fs::write(w.path.join("build/result"), "r").unwrap();
    let late = std::time::SystemTime::now() + std::time::Duration::from_secs(5);
    std::fs::File::open(w.path.join("build/result"))
        .unwrap()
        .set_modified(late)
        .unwrap();
    assert!(!worktrees::tidy(w).await);
    std::fs::remove_dir_all(w.path.join("build")).unwrap();
    assert!(worktrees::tidy(w).await);
    assert!(worktrees::list(&r.top).await.unwrap().is_empty());
}

#[tokio::test]
async fn discarding_takes_the_branch_along() {
    let r = Repo::new("discard");
    let w = worktrees::open(&r.top, Some("x")).await.unwrap().worktree;
    std::fs::write(w.path.join("a.txt"), "gone\n").unwrap();
    git_in(&w.path, &["commit", "-qam", "Gone"]);
    std::fs::write(w.path.join("more.txt"), "gone\n").unwrap();
    worktrees::discard(&w).await.unwrap();
    assert!(!w.path.exists() && r.git(&["branch", "--list", "agent/*"]).is_empty());
    assert!(worktrees::named(&r.top, Some("x")).await.is_err());
    // One whose folder was deleted by hand can be opened again, from its branch.
    let w = worktrees::open(&r.top, Some("y")).await.unwrap().worktree;
    std::fs::write(w.path.join("a.txt"), "kept\n").unwrap();
    git_in(&w.path, &["commit", "-qam", "Kept"]);
    std::fs::remove_dir_all(&w.path).unwrap();
    let again = worktrees::open(&r.top, Some("y")).await.unwrap();
    assert!(again.new);
    assert_eq!(
        std::fs::read_to_string(again.worktree.path.join("a.txt")).unwrap(),
        "kept\n"
    );
}
