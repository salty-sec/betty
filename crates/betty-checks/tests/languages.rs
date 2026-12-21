//! The syntax check against the real checkers, one test per language. Each test is skipped, with the reason
//! printed, when its checker isn't installed, so the suite passes on a machine that has only some of them.

use betty_checks::{FileCheck, check_file};
use std::path::{Path, PathBuf};

/// A fresh, empty project folder for one test, removed when dropped.
struct Project(PathBuf);

impl Project {
    fn new(name: &str) -> Project {
        let dir = std::env::temp_dir().join(format!("checks-it-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Project(dir)
    }

    fn write(&self, rel: &str, text: &str) -> PathBuf {
        let path = self.0.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    async fn check(&self, rel: &str) -> FileCheck {
        check_file(Path::new(rel), &self.0).await
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// True (after saying why) when the checker for this test isn't installed.
fn missing(result: &FileCheck, test: &str) -> bool {
    if let FileCheck::CheckerMissing(program) = result {
        eprintln!("skipping {test}: {program} isn't installed");
        return true;
    }
    false
}

/// The errors in a result, failing the test when there are none.
fn errors(result: FileCheck) -> Vec<String> {
    match result {
        FileCheck::Errors(e) => e,
        other => panic!("expected syntax errors, got {other:?}"),
    }
}

#[tokio::test]
async fn python() {
    let p = Project::new("python");
    p.write("ok.py", "import os\n\ndef f(x):\n    return x + 1\n");
    let clean = p.check("ok.py").await;
    if missing(&clean, "python") {
        return;
    }
    assert_eq!(clean, FileCheck::Clean);
    // An import of a module that doesn't exist is fine: nothing is imported.
    p.write(
        "imports.py",
        "import surely_not_a_real_module\nsurely_not_a_real_module.run()\n",
    );
    assert_eq!(p.check("imports.py").await, FileCheck::Clean);
    p.write("pkg/bad.py", "def f(x):\n    return (x +\n\nprint(1)\n");
    let errs = errors(p.check("pkg/bad.py").await);
    assert_eq!(errs.len(), 1);
    assert!(errs[0].starts_with("pkg/bad.py:2:"), "{errs:?}");
    // The file is never run: code at the top level would leave a file behind.
    p.write("side.py", "open('ran.txt', 'w').write('x')\n");
    assert_eq!(p.check("side.py").await, FileCheck::Clean);
    assert!(!p.0.join("ran.txt").exists());
}

#[tokio::test]
async fn javascript() {
    let p = Project::new("js");
    p.write(
        "ok.js",
        "const a = 1;\nfunction f() { return a + 1; }\nrequire('fs').writeFileSync('ran.txt', 'x');\n",
    );
    let clean = p.check("ok.js").await;
    if missing(&clean, "javascript") {
        return;
    }
    assert_eq!(clean, FileCheck::Clean);
    assert!(!p.0.join("ran.txt").exists());
    p.write("bad.js", "const a = 1;\nlet b = a +* 2;\n");
    let errs = errors(p.check("bad.js").await);
    assert_eq!(errs, vec!["bad.js:2:12: Unexpected token '*'".to_string()]);
    // ES modules in a .js file with no package.json are read as modules.
    p.write("esm.js", "import fs from 'node:fs';\nexport const x = 1;\n");
    assert_eq!(p.check("esm.js").await, FileCheck::Clean);
    p.write("esm-bad.js", "import fs from 'node:fs';\nexport const x = ;\n");
    let errs = errors(p.check("esm-bad.js").await);
    assert!(errs[0].starts_with("esm-bad.js:2:"), "{errs:?}");
    p.write("m.mjs", "export default function () {\n  return 1\n}}\n");
    let errs = errors(p.check("m.mjs").await);
    assert!(errs[0].starts_with("m.mjs:3:"), "{errs:?}");
}

#[tokio::test]
async fn typescript() {
    let p = Project::new("ts");
    p.write(
        "src/ok.ts",
        "import { thing } from './nowhere';\ninterface A { x: number }\nexport const a: A = { x: thing as number };\n",
    );
    let clean = p.check("src/ok.ts").await;
    if missing(&clean, "typescript") {
        return;
    }
    // Type errors and unresolved imports aren't syntax errors.
    assert_eq!(clean, FileCheck::Clean);
    p.write(
        "src/bad.ts",
        "const a: number = 1;\nfunction f(x: number {\n  return x;\n}\n",
    );
    let errs = errors(p.check("src/bad.ts").await);
    assert!(errs[0].starts_with("src/bad.ts:2:"), "{errs:?}");
    assert!(errs[0].contains("expected"), "{errs:?}");
    p.write("ui.tsx", "export const C = () => <div className=\"a\">{1}</div>;\n");
    assert_eq!(p.check("ui.tsx").await, FileCheck::Clean);
    p.write("ui-bad.tsx", "export const C = () => <div>\n  <span>\n</div>;\n");
    let errs = errors(p.check("ui-bad.tsx").await);
    assert!(errs.iter().all(|e| e.starts_with("ui-bad.tsx:")), "{errs:?}");
    // JSX in a .js file, as React projects write it, is read with the TypeScript parser.
    p.write("app.js", "export const App = () => <main>hi</main>;\n");
    assert_eq!(p.check("app.js").await, FileCheck::Clean);
}

#[tokio::test]
async fn c_and_cpp() {
    let p = Project::new("c");
    p.write("include/util.h", "#pragma once\nint twice(int x);\n");
    p.write(
        "src/main.c",
        "#include <stdio.h>\n#include \"util.h\"\nint main(void) {\n  return twice(1);\n}\n",
    );
    let clean = p.check("src/main.c").await;
    if missing(&clean, "c") {
        return;
    }
    assert_eq!(clean, FileCheck::Clean);
    p.write("src/bad.c", "int main(void) {\n  int x = 1\n  return x;\n}\n");
    // gcc puts this one at the start of the next line ("before 'return'"), clang at the end of this one.
    let errs = errors(p.check("src/bad.c").await);
    assert!(
        errs[0].starts_with("src/bad.c:2:") || errs[0].starts_with("src/bad.c:3:"),
        "{errs:?}"
    );
    // Names the build would define (with -D, or in a generated header) aren't syntax errors.
    p.write(
        "src/build.c",
        "int main(void) {\n  gen_t v = VERSION;\n  return helper(v);\n}\n",
    );
    assert_eq!(p.check("src/build.c").await, FileCheck::Clean);
    // A header found somewhere else in the project is used.
    p.write("lib/deep/thing.h", "int thing(void);\n");
    p.write(
        "src/uses.c",
        "#include \"thing.h\"\nint main(void) { return thing(); }\n",
    );
    assert_eq!(p.check("src/uses.c").await, FileCheck::Clean);
    // A header that isn't anywhere isn't a syntax error.
    p.write("src/lost.c", "#include \"not_here.h\"\nint main(void) { return 0; }\n");
    match p.check("src/lost.c").await {
        FileCheck::Skipped(why) => assert_eq!(why, "the header not_here.h wasn't found"),
        other => panic!("expected the check to be skipped, got {other:?}"),
    }
    // A file outside the project, included by path, isn't quoted back: the compiler's complaints about it are left
    // out, so its text never reaches the model.
    let outside = std::env::temp_dir().join(format!("checks-it-outside-{}", std::process::id()));
    std::fs::write(&outside, "aws_secret_access_key = hunter2\n").unwrap();
    p.write(
        "src/peek.c",
        &format!("#include \"{}\"\nint main(void) {{ return 0; }}\n", outside.display()),
    );
    let peek = p.check("src/peek.c").await;
    let _ = std::fs::remove_file(&outside);
    assert!(!format!("{peek:?}").contains("hunter2"), "{peek:?}");
    if let FileCheck::Errors(errs) = &peek {
        assert!(errs.iter().all(|e| e.starts_with("src/peek.c:")), "{errs:?}");
    }
    p.write(
        "a.cpp",
        "#include <vector>\nnamespace n { template <class T> T id(T x) { return x; } }\nint main() {}\n",
    );
    let cpp = p.check("a.cpp").await;
    if missing(&cpp, "c++") {
        return;
    }
    assert_eq!(cpp, FileCheck::Clean);
    p.write("b.cpp", "class A {\n  int x;\n\nint main() {}\n");
    assert!(!errors(p.check("b.cpp").await).is_empty());
}

#[tokio::test]
async fn rust() {
    let p = Project::new("rust");
    p.write("Cargo.toml", "[package]\nname = \"x\"\nedition = \"2021\"\n");
    // `mod` lines aren't followed: the file is read alone.
    p.write(
        "src/main.rs",
        "mod nowhere;\nfn main() {\n    let x = 1;\n    println!(\"{x}\");\n}\n",
    );
    let clean = p.check("src/main.rs").await;
    if missing(&clean, "rust") {
        return;
    }
    assert_eq!(clean, FileCheck::Clean);
    // Type errors aren't syntax errors.
    p.write("src/types.rs", "fn f() -> u32 { \"no\" }\n");
    assert_eq!(p.check("src/types.rs").await, FileCheck::Clean);
    p.write("src/bad.rs", "fn main() {\n    let x = 1\n    println!(\"{x}\");\n}\n");
    let errs = errors(p.check("src/bad.rs").await);
    assert!(errs[0].starts_with("src/bad.rs:2:"), "{errs:?}");
    // The edition comes from Cargo.toml: `async` is a keyword from 2018 on.
    p.write("src/kw.rs", "fn main() { let async = 1; }\n");
    assert!(!errors(p.check("src/kw.rs").await).is_empty());
    p.write("Cargo.toml", "[package]\nname = \"x\"\nedition = \"2015\"\n");
    assert_eq!(p.check("src/kw.rs").await, FileCheck::Clean);
}

#[tokio::test]
async fn java() {
    let p = Project::new("java");
    // Unknown classes and packages, and type errors, aren't syntax errors.
    p.write(
        "src/Good.java",
        "import com.example.Missing;\npublic class Good {\n    void f() { Missing m = new Missing(); call(); String s = 1; }\n}\n",
    );
    let clean = p.check("src/Good.java").await;
    if missing(&clean, "java") {
        return;
    }
    assert_eq!(clean, FileCheck::Clean);
    p.write(
        "src/Bad.java",
        "public class Bad {\n    void f() {\n        int x = ;\n    }\n}\n",
    );
    let errs = errors(p.check("src/Bad.java").await);
    assert_eq!(errs, vec!["src/Bad.java:3:17: illegal start of expression".to_string()]);
    // Nothing is written next to the source.
    assert!(!p.0.join("src/Good.class").exists());
}

#[tokio::test]
async fn shell() {
    let p = Project::new("shell");
    p.write(
        "ok.sh",
        "#!/bin/bash\nset -e\nif [[ -n \"$1\" ]]; then\n  touch ran.txt\nfi\n",
    );
    let clean = p.check("ok.sh").await;
    if missing(&clean, "shell") {
        return;
    }
    assert_eq!(clean, FileCheck::Clean);
    assert!(!p.0.join("ran.txt").exists());
    p.write("bad.sh", "#!/bin/bash\nif true; then\n  echo hi\n");
    let errs = errors(p.check("bad.sh").await);
    assert!(errs[0].starts_with("bad.sh:"), "{errs:?}");
    // A script with no extension is known by its `#!` line.
    p.write("bin/deploy", "#!/usr/bin/env bash\nfor x in a b; do\n  echo $x\n");
    assert!(!errors(p.check("bin/deploy").await).is_empty());
    // `#!/bin/sh` is read by the system's sh: where that is dash, bash-only syntax is an error.
    p.write("posix.sh", "#!/bin/sh\nf() { echo hi; }\nf\n");
    assert_eq!(p.check("posix.sh").await, FileCheck::Clean);
}

#[tokio::test]
async fn json() {
    let p = Project::new("json");
    p.write("ok.json", "{\"a\": [1, 2, {\"b\": null}]}\n");
    assert_eq!(p.check("ok.json").await, FileCheck::Clean);
    p.write("bad.json", "{\n  \"a\": 1,\n}\n");
    let errs = errors(p.check("bad.json").await);
    assert!(errs[0].starts_with("bad.json:3:"), "{errs:?}");
    // tsconfig.json takes comments and trailing commas.
    p.write(
        "tsconfig.json",
        "{\n  // strict\n  \"compilerOptions\": {\"strict\": true,},\n}\n",
    );
    assert_eq!(p.check("tsconfig.json").await, FileCheck::Clean);
    // A file that big isn't something written by hand.
    let big = format!("[{}0]", "0,".repeat(3 * 1024 * 1024));
    p.write("big.json", &big);
    assert!(matches!(p.check("big.json").await, FileCheck::Skipped(_)));
}

#[tokio::test]
async fn unknown_files_are_left_alone() {
    let p = Project::new("other");
    p.write("notes.txt", "hello");
    assert_eq!(p.check("notes.txt").await, FileCheck::Unsupported);
    p.write("index.html", "<p>hi");
    assert_eq!(p.check("index.html").await, FileCheck::Unsupported);
}
