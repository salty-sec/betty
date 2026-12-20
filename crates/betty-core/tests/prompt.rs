//! Putting the system prompt together from files.

use betty_core::prompt::{BUILT_IN, PromptSources, assemble, base, project_notes, rough_tokens};
use std::path::PathBuf;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("betty-prompt-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn folder_files_join_in_name_order_and_underscore_files_are_off() {
    let dir = temp_dir("folder");
    std::fs::write(dir.join("20-tools.md"), "Second.").unwrap();
    std::fs::write(dir.join("10-base.md"), "First.\n").unwrap();
    std::fs::write(dir.join("_15-off.md"), "Switched off.").unwrap();
    std::fs::write(dir.join("notes.json"), "Not a prompt.").unwrap();
    assert_eq!(base(Some(&dir)), "First.\n\nSecond.");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_or_missing_folder_gives_the_built_in_prompt() {
    let dir = temp_dir("empty");
    assert_eq!(base(Some(&dir)), BUILT_IN.trim());
    assert_eq!(base(None), BUILT_IN.trim());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agents_md_comes_first_and_claude_md_is_the_fallback() {
    let dir = temp_dir("notes");
    assert!(project_notes(&dir).is_none());
    std::fs::write(dir.join("CLAUDE.md"), "Claude notes").unwrap();
    assert_eq!(project_notes(&dir), Some(("CLAUDE.md", "Claude notes".into())));
    std::fs::write(dir.join("AGENTS.md"), "Agents notes").unwrap();
    assert_eq!(project_notes(&dir), Some(("AGENTS.md", "Agents notes".into())));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_assembled_prompt_has_notes_and_facts_but_no_names() {
    let dir = temp_dir("assemble");
    std::fs::write(dir.join("AGENTS.md"), "Run cargo test before finishing.").unwrap();
    let prompt = assemble(&PromptSources {
        folder: None,
        cwd: dir.clone(),
        date: "2026-12-20".into(),
    });
    assert!(prompt.contains("Run cargo test before finishing."));
    assert!(prompt.contains("Today's date: 2026-12-20"));
    assert!(prompt.contains(&dir.display().to_string()));
    for name in ["Betty", "Qwen", "Claude", "GPT", "Llama"] {
        assert!(!prompt.contains(name), "the prompt names {name}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_built_in_prompt_is_short() {
    // A short opening is speed on local hardware. Keep the built-in prompt well under a thousand tokens.
    assert!(
        rough_tokens(BUILT_IN) < 1_000,
        "built-in prompt is about {} tokens",
        rough_tokens(BUILT_IN)
    );
}
