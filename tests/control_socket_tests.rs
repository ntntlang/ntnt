//! Real worker processes, isolated queues and directories; no process-global env mutation.
#[path = "support/bounded_output.rs"]
mod bounded_output;
#[cfg(unix)]
#[path = "support/control_backlog.rs"]
mod control_backlog;

#[cfg(unix)]
mod unix {
    use super::bounded_output::{BoundedOutput, DEADLINE as HANG_GUARD};
    use super::control_backlog;
    use std::fs;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    use std::path::Path;
    use std::process::{Child, Command, Stdio};
    use std::time::Instant;

    const SOURCE: &str = "import { configure_queue } from \"std/jobs\"\nconfigure_queue(map { \"store\": \"sqlite::memory:\" })\njob Example on test { perform() { print(\"unused\") } }\n";
    fn command(dir: &Path) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        c.current_dir(dir)
            .env("XDG_RUNTIME_DIR", dir)
            .env_remove("NTNT_CONTROL_SOCKET")
            .env_remove("NTNT_WORKER_GROUP")
            .env_remove("NTNT_STRICT")
            .env("NTNT_ENV", "production");
        c
    }
    struct Worker(Child);
    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    impl Worker {
        fn start(dir: &Path, args: &[&str]) -> Self {
            Self(
                command(dir)
                    .args(["worker", "worker.tnt", "--concurrency", "2"])
                    .args(args)
                    .stdout(Stdio::null())
                    .stderr(Stdio::inherit())
                    .spawn()
                    .unwrap(),
            )
        }
        fn stop(&mut self) -> std::process::ExitStatus {
            assert!(
                self.0.try_wait().unwrap().is_none(),
                "worker exited before SIGINT"
            );
            // This child is still unreaped, so its PID cannot have been reused.
            assert_eq!(
                unsafe { libc::kill(self.0.id().try_into().unwrap(), libc::SIGINT) },
                0
            );
            wait_for(|| self.0.try_wait().unwrap().is_some());
            self.0.wait().unwrap()
        }
    }
    #[track_caller]
    fn wait_for(mut predicate: impl FnMut() -> bool) {
        let deadline = Instant::now() + HANG_GUARD;
        while !predicate() {
            assert!(Instant::now() < deadline, "worker fixture stalled");
            std::thread::yield_now();
        }
    }
    fn project() -> tempfile::TempDir {
        // Control endpoint fixtures need a short runtime path on every Unix.
        // Long source/runtime paths are constructed explicitly in their tests.
        let d = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(d.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(d.path().join("worker.tnt"), SOURCE).unwrap();
        d
    }
    fn status(dir: &Path, args: &[&str]) -> bool {
        let mut cmd = command(dir);
        if let Some(i) = args.iter().position(|a| *a == "--dir") {
            cmd.env("XDG_RUNTIME_DIR", args[i + 1]);
        }
        cmd.args(["workers", "status"])
            .args(args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .bounded_output()
            .status
            .success()
    }
    #[test]
    fn second_worker_cannot_steal_and_crash_recovers() {
        let d = project();
        let path = d.path().join("control.sock");
        let args = ["--control-socket", path.to_str().unwrap()];
        let mut first = Worker::start(d.path(), &args);
        wait_for(|| status(d.path(), &args));
        let inode = fs::metadata(&path).unwrap().ino();
        let mut second = Worker::start(d.path(), &args);
        wait_for(|| second.0.try_wait().unwrap().is_some());
        assert!(!second.0.wait().unwrap().success());
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        assert!(status(d.path(), &args));
        first.0.kill().unwrap();
        first.0.wait().unwrap();
        let mut recovered = Worker::start(d.path(), &args);
        wait_for(|| status(d.path(), &args));
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
        recovered.stop();
        assert!(!path.exists());
        assert!(d.path().join("control.sock.lock").exists());
    }
    #[test]
    fn groups_and_source_discovery_from_other_cwd() {
        let d = project();
        fs::write(d.path().join("ntnt.toml"), "").unwrap();
        let other = tempfile::tempdir().unwrap();
        let mut a = Worker::start(d.path(), &["--worker-group", "one"]);
        let mut b = Worker::start(d.path(), &["--worker-group", "two"]);
        for group in ["one", "two"] {
            wait_for(|| {
                status(
                    other.path(),
                    &["--dir", d.path().to_str().unwrap(), "--worker-group", group],
                )
            });
        }
        assert!(!d.path().join(".ntnt.sock").exists());
        a.stop();
        assert!(status(
            other.path(),
            &["--dir", d.path().to_str().unwrap(), "--worker-group", "two"]
        ));
        b.stop();
    }
    #[test]
    fn group_processes_share_endpoint_and_commands_reach_each() {
        let d = project();
        let args = ["--worker-group", "shared"];
        let mut a = Worker::start(d.path(), &args);
        wait_for(|| status(d.path(), &args));
        let mut b = Worker::start(d.path(), &args);
        let mut c = Worker::start(d.path(), &args);
        let sockets = || {
            fs::read_dir(d.path().join("ntnt"))
                .unwrap()
                .filter(|e| {
                    e.as_ref()
                        .unwrap()
                        .file_name()
                        .to_string_lossy()
                        .ends_with(".sock")
                })
                .count()
        };
        // A new slot can be visible before chmod, and a crashed worker leaves
        // its old slot behind. Only responses from all three prove readiness.
        let ready = || {
            let out = command(d.path())
                .args(["workers", "status"])
                .args(args)
                .bounded_output();
            out.status.success() && String::from_utf8_lossy(&out.stdout).contains("Process 3 of 3")
        };
        let output = |cmd: &[&str]| {
            let out = command(d.path())
                .args(["workers"])
                .args(cmd)
                .args(args)
                .bounded_output();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8_lossy(&out.stdout).into_owned()
        };
        wait_for(ready);
        let scaled = output(&["scale", "normal", "3"]);
        assert!(scaled.contains("in each of 3 processes"), "{scaled}");
        // Per-process semantics: every process now runs 3 normal workers.
        let table = output(&["status"]);
        let normal_rows = table
            .lines()
            .filter(|l| l.split_whitespace().next() == Some("normal"))
            .collect::<Vec<_>>();
        assert_eq!(normal_rows.len(), 3, "{table}");
        for row in normal_rows {
            assert_eq!(row.split_whitespace().nth(1), Some("3"), "{table}");
        }
        let snapshot: serde_json::Value =
            serde_json::from_str(&output(&["status", "--json"])).unwrap();
        assert_eq!(snapshot["schema_version"], 1);
        let processes = snapshot["processes"].as_array().unwrap();
        let mut pids: Vec<_> = processes
            .iter()
            .map(|p| p["pid"].as_u64().unwrap())
            .collect();
        let mut expected = [a.0.id() as u64, b.0.id() as u64, c.0.id() as u64];
        pids.sort();
        expected.sort();
        assert_eq!(pids, expected);
        for process in processes {
            assert!(process["sampled_at_unix_ms"].is_u64());
            assert_eq!(process["redis_transaction_conflicts"], 0);
            assert!(process.get("pending").is_none());
            assert!(process.get("paused_queues").is_none());
            let normal = process["bands"]
                .as_array()
                .unwrap()
                .iter()
                .find(|b| b["name"] == "normal")
                .unwrap();
            assert_eq!(normal["workers"], 3);
            for key in ["active", "completed", "failed", "avg_duration_ms"] {
                assert_eq!(normal[key], 0, "{key}: {normal}");
            }
        }
        // A crashed process leaves a stale slot; clients skip it and a new
        // process reclaims a free slot instead of failing.
        b.0.kill().unwrap();
        b.0.wait().unwrap();
        assert!(output(&["status"]).contains("Process 2 of 2"));
        let mut d2 = Worker::start(d.path(), &args);
        wait_for(ready);
        assert_eq!(sockets(), 3);
        for w in [&mut a, &mut c, &mut d2] {
            w.stop();
        }
        assert_eq!(sockets(), 0);
        assert!(!status(d.path(), &args));
    }
    #[test]
    fn json_status_failure_does_not_print_a_socket_path_or_a_snapshot() {
        let d = project();
        let out = command(d.path())
            .args([
                "workers",
                "status",
                "--json",
                "--control-socket",
                "private-canary.sock",
            ])
            .bounded_output();
        assert!(!out.status.success());
        assert!(out.stdout.is_empty());
        let message = String::from_utf8(out.stderr).unwrap();
        assert!(message.contains("worker status unavailable"), "{message}");
        assert!(!message.contains("private-canary"), "{message}");
    }

    #[test]
    fn replacement_file_survives_shutdown() {
        let d = project();
        let path = d.path().join("control.sock");
        let args = ["--control-socket", path.to_str().unwrap()];
        let mut a = Worker::start(d.path(), &args);
        wait_for(|| status(d.path(), &args));
        fs::remove_file(&path).unwrap();
        fs::write(&path, "replacement").unwrap();
        a.stop();
        assert_eq!(fs::read_to_string(path).unwrap(), "replacement");
    }

    #[test]
    fn simultaneous_startup_has_one_winner() {
        let d = project();
        let path = d.path().join("race.sock");
        let args = ["--control-socket", path.to_str().unwrap()];
        let mut a = Worker::start(d.path(), &args);
        let mut b = Worker::start(d.path(), &args);
        wait_for(|| a.0.try_wait().unwrap().is_some() || b.0.try_wait().unwrap().is_some());
        // Losing the sidecar lock can happen before the winner even binds.
        let (winner, loser) = if a.0.try_wait().unwrap().is_some() {
            (&mut b, &mut a)
        } else {
            (&mut a, &mut b)
        };
        assert!(!loser.0.wait().unwrap().success());
        wait_for(|| {
            assert!(
                winner.0.try_wait().unwrap().is_none(),
                "both workers exited"
            );
            status(d.path(), &args)
        });
        assert!(winner.stop().success());
    }

    #[test]
    fn unsafe_paths_fail_without_modification() {
        use std::os::unix::fs::symlink;
        for case in [
            "file",
            "socket_symlink",
            "lock_symlink",
            "unsafe_lock",
            "parent",
        ] {
            let d = project();
            let path = d.path().join("control.sock");
            let lock = d.path().join("control.sock.lock");
            let sentinel = d.path().join("sentinel");
            fs::write(&sentinel, "untouched").unwrap();
            match case {
                "file" => fs::write(&path, "untouched").unwrap(),
                "socket_symlink" => symlink(&sentinel, &path).unwrap(),
                "lock_symlink" => symlink(&sentinel, &lock).unwrap(),
                "unsafe_lock" => {
                    fs::write(&lock, "untouched").unwrap();
                    fs::set_permissions(&lock, fs::Permissions::from_mode(0o666)).unwrap();
                }
                "parent" => {
                    fs::set_permissions(d.path(), fs::Permissions::from_mode(0o777)).unwrap()
                }
                _ => unreachable!(),
            }
            let mut worker = Worker::start(d.path(), &["--control-socket", path.to_str().unwrap()]);
            wait_for(|| worker.0.try_wait().unwrap().is_some());
            assert!(!worker.0.wait().unwrap().success(), "{case}");
            assert_eq!(fs::read_to_string(&sentinel).unwrap(), "untouched");
            if case == "file" {
                assert_eq!(fs::read_to_string(&path).unwrap(), "untouched");
            }
            if case == "unsafe_lock" {
                assert_eq!(fs::metadata(&lock).unwrap().mode() & 0o777, 0o666);
            }
            if case.ends_with("symlink") {
                assert!(
                    fs::symlink_metadata(if case == "lock_symlink" { &lock } else { &path })
                        .unwrap()
                        .file_type()
                        .is_symlink()
                );
            }
        }
    }

    #[test]
    fn live_noncooperating_listener_and_replacement_socket_are_preserved() {
        use std::os::unix::net::UnixListener;
        let d = project();
        let path = d.path().join("live.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        let mut worker = Worker::start(d.path(), &["--control-socket", path.to_str().unwrap()]);
        wait_for(|| worker.0.try_wait().unwrap().is_some());
        assert!(!worker.0.wait().unwrap().success());
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
        drop(listener);
        let mut worker = Worker::start(d.path(), &["--control-socket", path.to_str().unwrap()]);
        wait_for(|| status(d.path(), &["--control-socket", path.to_str().unwrap()]));
        fs::remove_file(&path).unwrap();
        let _replacement = UnixListener::bind(&path).unwrap();
        let inode = fs::metadata(&path).unwrap().ino();
        worker.stop();
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    }

    #[test]
    fn cli_overrides_environment_and_relative_path_uses_project() {
        let d = project();
        let elsewhere = project();
        let source = d.path().join("worker.tnt");
        let mut worker = Worker(
            command(elsewhere.path())
                .args([
                    "worker",
                    source.to_str().unwrap(),
                    "--concurrency",
                    "2",
                    "--control-socket",
                    "chosen.sock",
                    "--worker-group",
                    "cli",
                ])
                .env("NTNT_CONTROL_SOCKET", "wrong.sock")
                .env("NTNT_WORKER_GROUP", "env")
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        wait_for(|| status(d.path(), &["--control-socket", "chosen.sock"]));
        let result = command(elsewhere.path())
            .args([
                "workers",
                "status",
                "--dir",
                d.path().to_str().unwrap(),
                "--control-socket",
                "chosen.sock",
            ])
            .env("NTNT_CONTROL_SOCKET", "wrong.sock")
            .bounded_output();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        assert!(!elsewhere.path().join("chosen.sock").exists());
        assert!(!d.path().join("wrong.sock").exists());
        worker.stop();
    }

    #[test]
    fn embedded_work_jobs_uses_source_context_and_env() {
        let d = project();
        let elsewhere = project();
        fs::write(
            d.path().join("worker.tnt"),
            format!("{SOURCE}\nimport {{ work_jobs }} from \"std/jobs\"\nwork_jobs()\n"),
        )
        .unwrap();
        let source = d.path().join("worker.tnt");
        let mut worker = Worker(
            command(elsewhere.path())
                .args(["run", source.to_str().unwrap()])
                .env("NTNT_CONTROL_SOCKET", "embedded.sock")
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        wait_for(|| status(d.path(), &["--control-socket", "embedded.sock"]));
        let failure = command(elsewhere.path())
            .args(["run", source.to_str().unwrap()])
            .env("NTNT_CONTROL_SOCKET", "embedded.sock")
            .bounded_output();
        assert!(!failure.status.success());
        assert!(String::from_utf8_lossy(&failure.stderr)
            .contains(d.path().join("embedded.sock").to_str().unwrap()));
        worker.stop();
        assert!(!d.path().join("embedded.sock").exists());
    }

    #[test]
    fn first_use_discovery_and_invalid_cli_are_side_effect_free() {
        let d = project();
        // macOS's normal TMPDIR can exceed sockaddr_un's pathname limit. Keep
        // this first-use XDG fixture short; fallback is a separate behavior.
        let runtime = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(runtime.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let result = command(d.path())
            .env("XDG_RUNTIME_DIR", runtime.path())
            .args(["workers", "status"])
            .bounded_output();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr)
            .contains(runtime.path().join("ntnt").to_str().unwrap()));
        assert_eq!(
            fs::metadata(runtime.path().join("ntnt")).unwrap().uid(),
            unsafe { libc::geteuid() }
        );
        assert_eq!(
            fs::metadata(runtime.path().join("ntnt")).unwrap().mode() & 0o777,
            0o700
        );
        assert_eq!(
            fs::read_dir(runtime.path().join("ntnt")).unwrap().count(),
            0
        );
        let result = command(d.path())
            .args([
                "worker",
                "worker.tnt",
                "--control-socket",
                "never.sock",
                "--unknown",
            ])
            .bounded_output();
        assert!(!result.status.success());
        assert!(!d.path().join("never.sock.lock").exists());
        let long = d.path().join(format!("{}.sock", "x".repeat(104)));
        let result = command(d.path())
            .args([
                "worker",
                "worker.tnt",
                "--control-socket",
                long.to_str().unwrap(),
            ])
            .bounded_output();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains(long.to_str().unwrap()));
        assert!(!long.exists());
    }

    #[test]
    fn worker_shuts_down_with_an_open_control_client() {
        use std::io::{ErrorKind, Read};
        let d = project();
        let path = d.path().join("slow.sock");
        let args = ["--control-socket", path.to_str().unwrap()];
        let mut worker = Worker::start(d.path(), &args);
        wait_for(|| status(d.path(), &args));
        // The unit test gates cancellation inside the partial read. Here the
        // worker can stop either before or after accepting the connection.
        let mut stream = ntnt::control_socket::connect_client(&path, HANG_GUARD).unwrap();
        assert!(worker.stop().success());
        assert!(!path.exists());
        stream.set_nonblocking(true).unwrap();
        wait_for(|| match stream.read(&mut [0]) {
            Ok(0) => true,
            Err(e) if e.kind() == ErrorKind::ConnectionReset => true,
            Err(e) if matches!(e.kind(), ErrorKind::Interrupted | ErrorKind::WouldBlock) => false,
            other => panic!("unexpected reply to an idle client: {other:?}"),
        });
    }
    #[test]
    fn embedded_async_options_override_env_and_fail_before_work() {
        let d = project();
        let elsewhere = project();
        let source = d.path().join("worker.tnt");
        fs::write(
            &source,
            format!(
                r#"{SOURCE}
import {{ work_async }} from "std/jobs"
import {{ exists }} from "std/fs"
import {{ sleep_ms }} from "std/concurrent"
let handles = work_async(map {{ "control_socket": "async.sock", "concurrency": 1 }})
if typeof(handles) == "Array" {{
    while !exists("release-host") {{ sleep_ms(10) }}
}}
"#
            ),
        )
        .unwrap();
        let mut worker = Worker(
            command(elsewhere.path())
                .args(["run", source.to_str().unwrap()])
                .env("NTNT_CONTROL_SOCKET", "wrong.sock")
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        wait_for(|| status(d.path(), &["--control-socket", "async.sock"]));
        let result = command(elsewhere.path())
            .args(["run", source.to_str().unwrap()])
            .env("NTNT_CONTROL_SOCKET", "wrong.sock")
            .bounded_output();
        assert!(!result.status.success());
        assert!(String::from_utf8_lossy(&result.stderr).contains("async.sock"));
        assert!(!d.path().join("wrong.sock").exists());
        worker.stop();
        assert!(!d.path().join("async.sock").exists());
    }

    #[test]
    fn env_group_and_cli_group_precedence() {
        let d = project();
        let mut worker = Worker(
            command(d.path())
                .args([
                    "worker",
                    "worker.tnt",
                    "--worker-group",
                    "chosen",
                    "--concurrency",
                    "2",
                ])
                .env("NTNT_WORKER_GROUP", "wrong")
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        wait_for(|| status(d.path(), &["--worker-group", "chosen"]));
        let result = command(d.path())
            .args(["workers", "status"])
            .env("NTNT_WORKER_GROUP", "chosen")
            .bounded_output();
        assert!(result.status.success());
        let result = command(d.path())
            .args(["workers", "status", "--worker-group", "chosen"])
            .env("NTNT_WORKER_GROUP", "wrong")
            .bounded_output();
        assert!(result.status.success());
        assert!(!status(d.path(), &["--worker-group", "wrong"]));
        worker.stop();
        let mut worker = Worker(
            command(d.path())
                .args(["worker", "worker.tnt", "--concurrency", "2"])
                .env("NTNT_WORKER_GROUP", "environment")
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        wait_for(|| status(d.path(), &["--worker-group", "environment"]));
        worker.stop();
    }

    #[test]
    fn cancelling_embedded_blocking_worker_closes_control_before_host_exit() {
        let d = project();
        fs::write(
            d.path().join("worker.tnt"),
            r#"
import { configure_queue, work_jobs } from "std/jobs"
import { spawn, cancel_task, try_await, sleep_ms } from "std/concurrent"
import { write_file, exists } from "std/fs"
configure_queue(map { "store": "sqlite::memory:" })
let handle = spawn(fn() { work_jobs(map { "control_socket": "cancel.sock", "concurrency": 1 }) })
while !exists("cancel-now") { sleep_ms(10) }
cancel_task(handle)
let result = try_await(handle)
write_file("cancelled.txt", "done")
while !exists("release-host") { sleep_ms(10) }
"#,
        )
        .unwrap();
        let mut host = Worker(
            command(d.path())
                .args(["run", "worker.tnt"])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        wait_for(|| status(d.path(), &["--control-socket", "cancel.sock"]));
        fs::write(d.path().join("cancel-now"), "go").unwrap();
        wait_for(|| d.path().join("cancelled.txt").exists());
        wait_for(|| !d.path().join("cancel.sock").exists());
        assert!(host.0.try_wait().unwrap().is_none());
        host.stop();
    }

    #[test]
    fn long_xdg_runtime_uses_the_same_safe_fallback_for_server_and_client() {
        let d = project();
        let long_runtime = d.path().join("r".repeat(140));
        fs::create_dir(&long_runtime).unwrap();
        fs::set_permissions(&long_runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let before = command(d.path())
            .env("XDG_RUNTIME_DIR", &long_runtime)
            .args(["workers", "status"])
            .bounded_output();
        assert!(!before.status.success());
        let fallback = format!("/tmp/ntnt-{}", unsafe { libc::geteuid() });
        assert!(String::from_utf8_lossy(&before.stderr).contains(&fallback));
        assert!(!long_runtime.join("ntnt").exists());
        let mut worker = Worker(
            command(d.path())
                .env("XDG_RUNTIME_DIR", &long_runtime)
                .args(["worker", "worker.tnt", "--concurrency", "2"])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        wait_for(|| {
            command(d.path())
                .env("XDG_RUNTIME_DIR", &long_runtime)
                .args(["workers", "status"])
                .bounded_output()
                .status
                .success()
        });
        assert_eq!(fs::metadata(&fallback).unwrap().mode() & 0o777, 0o700);
        assert_eq!(fs::metadata(&fallback).unwrap().uid(), unsafe {
            libc::geteuid()
        });
        assert!(!d.path().join(".ntnt.sock").exists());
        worker.stop();
    }

    #[test]
    fn projects_share_runtime_storage_without_collision_even_with_long_source_paths() {
        let d = project();
        let nested = d.path().join("x".repeat(140));
        fs::create_dir(&nested).unwrap();
        fs::set_permissions(&nested, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(nested.join("worker.tnt"), SOURCE).unwrap();
        let mut a = Worker::start(d.path(), &[]);
        let mut b = Worker(
            command(d.path())
                .args([
                    "worker",
                    nested.join("worker.tnt").to_str().unwrap(),
                    "--concurrency",
                    "2",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()
                .unwrap(),
        );
        for project in [d.path(), nested.as_path()] {
            wait_for(|| {
                command(d.path())
                    .args(["workers", "status", "--dir", project.to_str().unwrap()])
                    .bounded_output()
                    .status
                    .success()
            });
        }
        let sockets = fs::read_dir(d.path().join("ntnt"))
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .path()
                    .extension()
                    .is_some_and(|e| e == "sock")
            })
            .count();
        assert_eq!(sockets, 2);
        assert!(!nested.join(".ntnt.sock").exists());
        a.stop();
        assert!(command(d.path())
            .args(["workers", "status", "--dir", nested.to_str().unwrap()])
            .bounded_output()
            .status
            .success());
        b.stop();
    }

    #[test]
    fn status_reaches_the_new_owner_after_a_full_listener_closes() {
        let d = project();
        let path = d.path().join("busy.sock");
        let (listener, pending) = control_backlog::fill(&path);
        drop(listener);
        drop(pending);
        assert!(path.exists(), "stale socket must still be present");

        // The unit test controls the exact retry. Let an actual worker serve
        // the CLI so the test thread never has to beat its response timeout.
        let args = ["--control-socket", path.to_str().unwrap()];
        let mut worker = Worker::start(d.path(), &args);
        wait_for(|| status(d.path(), &args));
        let result = command(d.path())
            .args(["workers", "status"])
            .args(args)
            .bounded_output();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let table = String::from_utf8(result.stdout).unwrap();
        assert!(
            table
                .lines()
                .any(|line| line.split_whitespace().take(2).eq(["normal", "2"])),
            "{table}"
        );
        assert!(worker.stop().success());
        assert!(!path.exists());
    }

    #[test]
    fn ambiguous_full_backlog_cannot_be_stolen() {
        let d = project();
        let path = d.path().join("backlog.sock");
        let (_listener, _pending) = control_backlog::fill(&path);
        let inode = fs::metadata(&path).unwrap().ino();
        let mut worker = Worker::start(d.path(), &["--control-socket", path.to_str().unwrap()]);
        wait_for(|| worker.0.try_wait().unwrap().is_some());
        assert!(!worker.0.wait().unwrap().success());
        assert_eq!(fs::metadata(&path).unwrap().ino(), inode);
    }
}

#[cfg(windows)]
#[test]
fn windows_control_is_explicitly_unsupported() {
    use bounded_output::BoundedOutput;
    use ntnt::control_socket::{resolve, start_control_socket, ControlOptions};
    let d = tempfile::tempdir().unwrap();
    let explicit = ControlOptions {
        control_socket: Some(d.path().join("socket")),
        worker_group: None,
    };
    assert_eq!(
        resolve(d.path(), &explicit).unwrap_err().kind(),
        std::io::ErrorKind::Unsupported
    );
    assert!(start_control_socket(&explicit).is_err());
    let result = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["workers", "status"])
        .bounded_output();
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("unsupported on Windows"));
    let json = std::process::Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["workers", "status", "--json"])
        .bounded_output();
    assert!(!json.status.success());
    assert!(json.stdout.is_empty());
    assert!(String::from_utf8_lossy(&json.stderr).contains("unsupported on Windows"));
}
