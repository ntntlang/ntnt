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
fn task_removal_keeps_explicit_paths_and_existing_write_destinations() {
    let root = tempfile::tempdir().unwrap();
    let app = root.path().join("app");
    let cwd = root.path().join("cwd");
    write(&cwd.join("only-here"), "keep");
    write(&app.join("bytes"), "unrelated");
    write(&app.join("atomic"), "unrelated");
    write(
        &app.join("main.tnt"),
        r#"
import { spawn, await_task } from "std/concurrent"
import { remove, write_bytes, write_file_atomic, read_bytes } from "std/fs"
import { resolve_missing } from "std/path"
let explicit = unwrap(resolve_missing(".")) + "/scratch"
unwrap(write_bytes("bytes", [0, 255]))
let result = spawn(fn() {
    unwrap(write_file_atomic("atomic", [1, 2], map { "sync": false }))
    unwrap(write_bytes(explicit, [3]))
    assert(unwrap(read_bytes(explicit))[0] == 3)
    unwrap(remove(explicit))
    return is_err(remove("only-here"))
})
print(unwrap(await_task(result)))
"#,
    );
    let (lines, stderr) = run(&cwd, "../app/main.tnt");
    assert_eq!(lines, ["true"], "{stderr}");
    assert!(!cwd.join("scratch").try_exists().unwrap());
    assert_eq!(std::fs::read(cwd.join("only-here")).unwrap(), b"keep");
    assert_eq!(std::fs::read(cwd.join("bytes")).unwrap(), [0, 255]);
    assert_eq!(std::fs::read(cwd.join("atomic")).unwrap(), [1, 2]);
    for name in ["bytes", "atomic"] {
        assert_eq!(std::fs::read(app.join(name)).unwrap(), b"unrelated");
    }
}

#[test]
fn empty_task_path_does_not_remove_the_script_directory() {
    let root = tempfile::tempdir().unwrap();
    let main = root.path().join("app/main.tnt");
    write(
        &main,
        r#"
import { spawn, await_task } from "std/concurrent"
import { remove_dir_all } from "std/fs"
print(unwrap(await_task(spawn(fn() {
    let outcome = remove_dir_all("")
    assert(is_err(outcome))
    return str(outcome)
}))))
"#,
    );
    let (lines, stderr) = run(root.path(), "app/main.tnt");
    assert!(
        lines[0].contains(r#"remove_dir_all(""): empty path"#),
        "{lines:?} {stderr}"
    );
    assert!(main.is_file());
}

#[cfg(unix)]
#[test]
fn task_removal_does_not_use_a_lossy_script_directory() {
    use std::os::unix::ffi::OsStringExt;
    let root = tempfile::tempdir().unwrap();
    let real = root
        .path()
        .join(std::ffi::OsString::from_vec(b"app-\xff".to_vec()));
    if let Err(e) = std::fs::create_dir(&real) {
        if cfg!(target_os = "macos") && e.raw_os_error() == Some(libc::EILSEQ) {
            assert!(!real.exists());
            return;
        }
        panic!("cannot create fixture: {e}");
    }
    let other = root.path().join("app-\u{fffd}/file");
    write(&other, "unrelated");
    write(
        &real.join("main.tnt"),
        r#"
import { spawn, await_task } from "std/concurrent"
import { remove } from "std/fs"
print(unwrap(await_task(spawn(fn() {
    let outcome = remove("file")
    assert(is_err(outcome))
    return str(outcome)
}))))
"#,
    );
    std::os::unix::fs::symlink(&real, root.path().join("app")).unwrap();
    let (lines, stderr) = run(root.path(), "app/main.tnt");
    for detail in [
        r#"remove("file")"#,
        "script directory",
        "app-\u{fffd}",
        "U+FFFD",
    ] {
        assert!(lines[0].contains(detail), "{lines:?} {stderr}");
    }
    assert_eq!(std::fs::read(other).unwrap(), b"unrelated");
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
