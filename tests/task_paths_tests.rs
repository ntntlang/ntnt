//! A relative path means the same file in a task as in the code around it.
#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;
use std::path::Path;
use std::process::Command;

const SCRIPT: &str = r##"
import { spawn, await_task, after, parallel, race } from "std/concurrent"
import { read_file, read_bytes, write_file, exists, mkdir_all } from "std/fs"

fn which() {
    let t = read_file("data.txt") otherwise { return "missing" }
    return trim(t)
}
fn page() {
    let t = template("views/v.html", map { "x": 1 }) otherwise { return "missing" }
    return trim(t)
}
fn save(name) {
    let _written = write_file(name, "new") otherwise { return "failed" }
    return "saved"
}
fn in_task(f) { return unwrap(await_task(spawn(f))) }

print("main #{which()} #{page()}")
print("spawn #{in_task(fn() { which() })} #{in_task(fn() { page() })}")
print("after #{unwrap(await_task(after(1, fn() { which() })))}")
print("parallel #{unwrap(parallel([fn() { which() }])[0])}")
print("race #{unwrap(race([fn() { which() }]))}")
print("old #{in_task(fn() { trim(unwrap(read_file("only-here.txt"))) })}")
print("old #{in_task(fn() { exists("only-here.txt") })}")
print("save #{in_task(fn() { save("new.txt") })} #{in_task(fn() { save("out/new.txt") })}")
print("mkdir #{in_task(fn() { is_ok(mkdir_all("out/cache")) })}")
"##;

fn write(path: &Path, text: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn run(from: &Path, script: &str) -> (Vec<String>, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["run", script])
        .current_dir(from)
        .bounded_output();
    let stderr = String::from_utf8_lossy(&output.stderr).to_string();
    assert!(output.status.success(), "{stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    (stdout.lines().map(str::to_string).collect(), stderr)
}

fn app(root: &Path) {
    write(&root.join("app/main.tnt"), SCRIPT);
    write(&root.join("app/data.txt"), "APP");
    write(&root.join("app/views/v.html"), "app {{x}}{{> part}}");
    write(&root.join("app/views/partials/part.html"), " part");
}

const SAME_AS_MAIN: [&str; 5] = [
    "main APP app 1 part",
    "spawn APP app 1 part",
    "after APP",
    "parallel APP",
    "race APP",
];

#[test]
fn a_task_reads_the_same_files_as_the_code_around_it() {
    let dir = tempfile::tempdir().unwrap();
    app(dir.path());
    let elsewhere = dir.path().join("elsewhere");
    write(&elsewhere.join("data.txt"), "OTHER");
    write(
        &elsewhere.join("views/partials/part.html"),
        " another folder's",
    );
    // Only the working directory has these. Tasks could always use them.
    write(&elsewhere.join("only-here.txt"), "KEPT");
    std::fs::create_dir(elsewhere.join("out")).unwrap();

    let (lines, stderr) = run(&elsewhere, "../app/main.tnt");
    assert_eq!(lines[..5], SAME_AS_MAIN, "{stderr}");
    assert_eq!(
        lines[5..],
        ["old KEPT", "old true", "save saved saved", "mkdir true"]
    );
    // It makes missing folders, so another folder's `out` doesn't attract it.
    assert!(dir.path().join("app/out/cache").is_dir());
    assert!(!elsewhere.join("out/cache").exists());
    let text = |path: &str| std::fs::read_to_string(dir.path().join(path)).ok();
    assert_eq!(text("app/new.txt").as_deref(), Some("new"));
    assert_eq!(text("elsewhere/new.txt"), None);
    assert_eq!(text("elsewhere/out/new.txt").as_deref(), Some("new"));

    let warned = |path: &str| {
        stderr
            .matches(&format!("[WARN] {path:?} in a task"))
            .count()
    };
    // Each is named once, however many tasks use it.
    assert_eq!(warned("data.txt"), 1, "{stderr}");
    assert_eq!(warned("part"), 1, "{stderr}");
    assert_eq!(warned("only-here.txt"), 1, "{stderr}");
    assert_eq!(warned("out/new.txt"), 1, "{stderr}");
    assert_eq!(warned("new.txt"), 0, "{stderr}");
}

#[test]
fn task_removal_never_retargets_the_working_directory() {
    let root = tempfile::tempdir().unwrap();
    let app = root.path().join("app");
    let cwd = root.path().join("cwd");
    for dir in [&app, &cwd] {
        write(&dir.join("file"), "keep");
        write(&dir.join("tree/child"), "keep");
        std::fs::create_dir(dir.join("empty")).unwrap();
    }
    write(
        &app.join("main.tnt"),
        r#"
import { spawn, await_task } from "std/concurrent"
import { remove, remove_dir, remove_dir_all } from "std/fs"
let result = unwrap(await_task(spawn(fn() {
    unwrap(remove("file"))
    unwrap(remove_dir("empty"))
    unwrap(remove_dir_all("tree"))
    return [is_err(remove("file")), is_err(remove_dir("empty")), is_err(remove_dir_all("tree"))]
})))
print(result)
"#,
    );
    let (lines, stderr) = run(&cwd, "../app/main.tnt");
    assert_eq!(lines, ["[true, true, true]"], "{stderr}");
    for name in ["file", "empty", "tree"] {
        assert!(!app.join(name).try_exists().unwrap());
    }
    assert_eq!(std::fs::read(cwd.join("file")).unwrap(), b"keep");
    assert!(cwd.join("empty").is_dir());
    assert_eq!(std::fs::read(cwd.join("tree/child")).unwrap(), b"keep");
}

#[test]
fn writes_use_the_active_script_even_when_the_working_directory_has_a_match() {
    let root = tempfile::tempdir().unwrap();
    let app = root.path().join("app");
    let cwd = root.path().join("cwd");
    let sentinels = [
        "bytes",
        "atomic",
        "module",
        "task",
        "task-atomic",
        "elsewhere/file",
    ];
    for name in sentinels {
        write(&cwd.join(name), "unrelated");
    }
    write(&app.join("bytes"), "previous bytes");
    write(&app.join("atomic"), "replace me");
    write(
        &app.join("lib/files.tnt"),
        r#"
import { write_bytes as store } from "std/fs"
unwrap(store("module", [1]))
export fn save(name) { is_ok(store(name, [65, 0, 255])) }
"#,
    );
    write(
        &app.join("main.tnt"),
        r#"
import { spawn, await_task } from "std/concurrent"
import { write_file_atomic, read_bytes } from "std/fs"
import "std/fs" as fs
import { cwd } from "std/env"
import { save } from "./lib/files.tnt"
unwrap(fs.write_bytes("bytes", [0, 255]))
unwrap(write_file_atomic("atomic", "new", map { "sync": false }))
print(unwrap(read_bytes("bytes")))
assert(save("helper"))
let task = spawn(fn() {
    assert(save("task"))
    unwrap(write_file_atomic("task-atomic", [2, 3], map { "sync": false }))
    return !save("elsewhere/file")
})
print(unwrap(await_task(task)))
let explicit = cwd() + "/explicit"
unwrap(fs.write_bytes(explicit, [9]))
assert(unwrap(read_bytes(explicit))[0] == 9)
unwrap(write_file_atomic(explicit, [10], map { "sync": false }))
"#,
    );
    let (lines, stderr) = run(&cwd, "../app/main.tnt");
    assert_eq!(lines, ["[0, 255]", "true"], "{stderr}");
    for (name, expected) in [
        ("bytes", &[0, 255][..]),
        ("atomic", b"new"),
        ("lib/module", &[1]),
        ("helper", &[65, 0, 255]),
        ("task", &[65, 0, 255]),
        ("task-atomic", &[2, 3]),
    ] {
        assert_eq!(std::fs::read(app.join(name)).unwrap(), expected, "{name}");
    }
    assert_eq!(std::fs::read(cwd.join("explicit")).unwrap(), [10]);
    assert!(!app.join("explicit").try_exists().unwrap());
    for name in sentinels {
        assert_eq!(
            std::fs::read(cwd.join(name)).unwrap(),
            b"unrelated",
            "{name}"
        );
    }
}

#[test]
fn exclusive_creates_only_beside_the_script_or_reports_unsupported() {
    let root = tempfile::tempdir().unwrap();
    let cwd = root.path().join("cwd");
    let app = root.path().join("app");
    write(&cwd.join("once"), "unrelated");
    write(
        &app.join("main.tnt"),
        r#"
import { write_file_exclusive as create } from "std/fs"
import { spawn, await_task } from "std/concurrent"
let first = spawn(fn() { is_ok(create("once", [0, 255], map { "sync": false })) })
print(unwrap(await_task(first)))
print(create("once", "replacement"))
print(is_ok(create("main-only", "exclusive")))
"#,
    );
    let (lines, stderr) = run(&cwd, "../app/main.tnt");
    assert_eq!(lines.len(), 3, "{stderr}");
    assert!(!cwd.join("main-only").try_exists().unwrap());
    if cfg!(unix) {
        assert_eq!(lines[2], "true");
        assert_eq!(std::fs::read(app.join("main-only")).unwrap(), b"exclusive");
        assert_eq!(lines[0], "true", "{stderr}");
        assert!(lines[1].contains("already_exists:"), "{lines:?}");
        assert_eq!(std::fs::read(app.join("once")).unwrap(), [0, 255]);
    } else {
        assert_eq!(lines[0], "false");
        assert!(lines[1].contains("unsupported:"), "{lines:?}");
        assert_eq!(lines[2], "false");
        assert!(!app.join("main-only").try_exists().unwrap());
        assert!(!app.join("once").try_exists().unwrap());
    }
    assert_eq!(std::fs::read(cwd.join("once")).unwrap(), b"unrelated");
}

#[test]
fn nothing_changes_when_run_from_the_app_folder() {
    let dir = tempfile::tempdir().unwrap();
    app(dir.path());
    write(&dir.path().join("app/only-here.txt"), "KEPT");
    std::fs::create_dir(dir.path().join("app/out")).unwrap();
    for script in ["main.tnt", "./main.tnt"] {
        let (lines, stderr) = run(&dir.path().join("app"), script);
        assert_eq!(lines[..5], SAME_AS_MAIN, "{stderr}");
        assert_eq!(
            lines[5..],
            ["old KEPT", "old true", "save saved saved", "mkdir true"]
        );
        assert!(!stderr.contains("in a task"), "{stderr}");
    }
}
