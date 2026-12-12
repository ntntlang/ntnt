use std::process::Command;

fn project() -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("migrations")).unwrap();
    std::fs::write(
        root.path().join("ntnt.toml"),
        r#"
[databases.app]
engine = "postgresql"
migrations_dir = "migrations"
schema = "app"
[databases.app.targets.local]
connection_secret = "DB_TARGET"
database = "target"
role = "target_role"
[secrets.DB_TARGET]
"#,
    )
    .unwrap();
    root
}
/// `ntnt db status` in `root` with the development env provider and no
/// DB_TARGET, whatever the developer's shell sets: a test that reaches the
/// secret gets DB_SECRET, never a connection (#382).
fn inspect(root: &std::path::Path) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["db", "status", "--target", "local", "--json"])
        .env("NTNT_ENV", "development")
        .env("NTNT_SECRETS_PROVIDER", "env")
        .env_remove("DB_TARGET")
        .current_dir(root)
        .output()
        .unwrap();
    serde_json::from_slice(&output.stdout).unwrap()
}

#[test]
fn duplicate_numeric_ids_are_rejected_before_connecting() {
    let root = project();
    for name in ["0001_one.sql", "01_two.sql"] {
        std::fs::write(
            root.path().join("migrations").join(name),
            "CREATE TABLE app.t (id int);",
        )
        .unwrap();
    }
    assert_eq!(
        inspect(root.path())["diagnostics"][0]["code"],
        "DB_DUPLICATE_ID"
    );
}

/// #422: a refused migrations entry is named relative to the project in the
/// report's message and `source`, and the next action is about the
/// migrations directory, not the manifest (cli-07, cli-19).
#[test]
fn inventory_refusals_name_the_entry_in_the_report() {
    let supported = "SELECT NOT EXISTS (SELECT 1 FROM app.t WHERE id IS NULL)";
    let unsupported = "SELECT NOT EXISTS (SELECT 1 FROM app.t WHERE kind = 'snmp' GROUP BY tenant_id, options->>'oid' HAVING count(*) > 1)";
    for (entry, contents, code, says) in [
        (
            "migrations/0001_one.sql~".to_owned(),
            "x".to_owned(),
            "DB_CONFIG",
            "only <id>_<name>.sql migrations",
        ),
        (
            "migrations/0001_one.toml".to_owned(),
            "intent_ids = [\"x\"\n".to_owned(),
            "DB_METADATA_UNSUPPORTED",
            "line 1, column 19",
        ),
        (
            "migrations/0001_one.toml".to_owned(),
            format!("[requires]\ncheck_types_known = {supported:?}\nsnmp_oid_unique = {unsupported:?}\n"),
            "DB_CHECK_UNSUPPORTED",
            "snmp_oid_unique ([requires])",
        ),
    ] {
        let root = project();
        std::fs::write(
            root.path().join("migrations/0001_one.sql"),
            "CREATE TABLE app.t (id int);",
        )
        .unwrap();
        std::fs::write(root.path().join(&entry), contents).unwrap();
        let report = inspect(root.path());
        let d = &report["diagnostics"][0];
        assert_eq!(d["code"], code, "{d}");
        assert_eq!(d["source"], entry.as_str(), "{d}");
        let message = d["message"].as_str().unwrap();
        assert!(message.starts_with(&format!("{entry}: ")), "{d}");
        assert!(message.contains(says), "{d}");
        assert!(!message.contains("check_types_known"), "{d}");
        let next_action = d["next_action"].as_str().unwrap();
        assert!(!next_action.contains("[databases.<name>]"), "{d}");
    }
}

/// #422: a `.gitkeep` or README in migrations/ no longer stops every
/// command: inspection gets past the inventory to the unset secret.
#[test]
fn dotfiles_and_readmes_in_migrations_are_ignored() {
    let root = project();
    std::fs::write(
        root.path().join("migrations/0001_one.sql"),
        "CREATE TABLE app.t (id int);",
    )
    .unwrap();
    for entry in [".gitkeep", "README.md"] {
        std::fs::write(root.path().join("migrations").join(entry), "").unwrap();
    }
    let report = inspect(root.path());
    assert_eq!(report["diagnostics"][0]["code"], "DB_SECRET", "{report}");
}

/// `ntnt db <args> --json` in `dir` without secrets: its first diagnostic.
fn first_diagnostic(dir: &std::path::Path, args: &[&str]) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .arg("db")
        .args(args)
        .arg("--json")
        .env_remove("DB_TARGET")
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(!output.status.success(), "{args:?} passed");
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&output.stderr)));
    report["diagnostics"][0].clone()
}
fn says(d: &serde_json::Value, fragments: &[&str]) {
    let message = d["message"].as_str().unwrap();
    for fragment in fragments {
        assert!(message.contains(fragment), "{fragment:?} missing: {d}");
    }
}

/// #422 (cli-11): a manifest that cannot be captured is named as the user
/// gave it, with the cause, and following the advice resolves it.
#[test]
fn an_unreadable_manifest_is_named_with_its_cause() {
    let root = project();
    let routes = root.path().join("routes");
    std::fs::create_dir(&routes).unwrap();
    let status = ["status", "--target", "local"];
    fn manifest(name: &str) -> Vec<&str> {
        vec!["status", "--target", "local", "--manifest", name]
    }
    // From a project subdirectory, ntnt.toml is not in the current directory.
    let d = first_diagnostic(&routes, &status);
    assert_eq!(d["code"], "DB_INPUT_IO", "{d}");
    assert_eq!(d["source"], "ntnt.toml", "{d}");
    says(&d, &["ntnt.toml", "not found", "--manifest"]);
    let next_action = d["next_action"].as_str().unwrap();
    assert!(next_action.contains("--manifest"), "{d}");
    // ntnt db new reads the manifest the same way.
    let d = first_diagnostic(&routes, &["new", "second"]);
    assert_eq!(d["code"], "DB_INPUT_IO", "{d}");
    says(&d, &["ntnt.toml", "not found", "--manifest"]);
    // Following the advice: the manifest is captured; the unset secret stops.
    let d = first_diagnostic(&routes, &manifest("../ntnt.toml"));
    assert_eq!(d["code"], "DB_SECRET", "{d}");
    let d = first_diagnostic(root.path(), &manifest("nope.toml"));
    assert_eq!(d["source"], "nope.toml", "{d}");
    says(&d, &["nope.toml", "not found"]);
    std::fs::create_dir(root.path().join("dir.toml")).unwrap();
    says(
        &first_diagnostic(root.path(), &manifest("dir.toml")),
        &["dir.toml", "not a regular file"],
    );
    std::fs::write(root.path().join("big.toml"), vec![b'#'; (1 << 20) + 1]).unwrap();
    says(
        &first_diagnostic(root.path(), &manifest("big.toml")),
        &["big.toml", "larger than 1 MiB"],
    );
    std::fs::hard_link(
        root.path().join("ntnt.toml"),
        root.path().join("linked.toml"),
    )
    .unwrap();
    let d = first_diagnostic(root.path(), &manifest("linked.toml"));
    assert_eq!(d["code"], "DB_INPUT_IO", "{d}");
    says(&d, &["linked.toml", "more than one hard link"]);
    std::fs::remove_file(root.path().join("linked.toml")).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("ntnt.toml", root.path().join("link.toml")).unwrap();
        let d = first_diagnostic(root.path(), &manifest("link.toml"));
        says(&d, &["link.toml", "a symbolic link"]);
        assert!(
            d["next_action"].as_str().unwrap().contains("--manifest"),
            "{d}"
        );
        // Following the advice: the file the link points to.
        let d = first_diagnostic(root.path(), &manifest("ntnt.toml"));
        assert_eq!(d["code"], "DB_SECRET", "{d}");
        use std::os::unix::fs::PermissionsExt;
        let locked = root.path().join("locked.toml");
        std::fs::copy(root.path().join("ntnt.toml"), &locked).unwrap();
        std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
        // A user who can read it anyway (root) cannot see this refusal.
        if std::fs::read(&locked).is_err() {
            says(
                &first_diagnostic(root.path(), &manifest("locked.toml")),
                &["locked.toml", "cannot be read", "denied"],
            );
        }
    }
}

/// #422 (cli-11): a missing or unreadable --plan file is named the same way.
#[test]
fn an_unreadable_plan_file_is_named_with_its_cause() {
    let root = project();
    let migrate = |plan: &str| {
        first_diagnostic(
            root.path(),
            &["migrate", "--target", "local", "--plan", plan],
        )
    };
    let d = migrate("missing.json");
    assert_eq!(d["code"], "DB_INPUT_IO", "{d}");
    assert_eq!(d["source"], "missing.json", "{d}");
    says(&d, &["--plan", "missing.json", "not found"]);
    assert!(
        d["next_action"]
            .as_str()
            .unwrap()
            .contains("ntnt db plan --out"),
        "{d}"
    );
    std::fs::create_dir(root.path().join("plans")).unwrap();
    says(
        &migrate("plans"),
        &["--plan", "plans", "not a regular file"],
    );
    let d = first_diagnostic(
        root.path(),
        &["reconcile", "--target", "local", "--plan", "missing.json"],
    );
    says(&d, &["--plan", "missing.json", "not found"]);
}

#[test]
fn db_reports_manifest_errors_as_versioned_json() {
    let root = tempfile::tempdir().unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["db", "status", "--target", "local", "--json"])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| panic!("not JSON: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(report["format_version"], 1);
    assert_eq!(report["outcome"], "unknown");
    assert_eq!(report["diagnostics"][0]["code"], "DB_INPUT_IO");
}

#[test]
fn stalled_authentication_is_bounded_and_credentials_are_redacted() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (stop_tx, stop_rx) = std::sync::mpsc::channel::<()>();
    let server = std::thread::spawn(move || {
        let (_stream, _) = listener.accept().unwrap();
        let _ = stop_rx.recv_timeout(std::time::Duration::from_secs(12));
    });
    let root = project();
    let secret=format!("host=127.0.0.1 port={port} user=target_role dbname=target password=ntnt245_private_canary sslmode=disable");
    let start = std::time::Instant::now();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["db", "status", "--target", "local", "--json"])
        .env("DB_TARGET", secret)
        .env("NTNT_SECRETS_PROVIDER", "env")
        .env("NTNT_ENV", "development")
        .current_dir(root.path())
        .output()
        .unwrap();
    stop_tx.send(()).unwrap();
    server.join().unwrap();
    assert!(start.elapsed() < std::time::Duration::from_secs(10));
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(!stdout.contains("ntnt245_private_canary"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("ntnt245_private_canary"));
    let report: serde_json::Value = serde_json::from_str(&stdout).unwrap();
    assert_eq!(report["diagnostics"][0]["code"], "DB_TIMEOUT");
    assert!(!output.status.success());
}

#[test]
fn unsupported_metadata_and_unsafe_paths_are_explicit_errors() {
    let root = project();
    std::fs::write(
        root.path().join("migrations/1_first.sql"),
        "CREATE TABLE app.t(id INT);",
    )
    .unwrap();
    for metadata in [
        "requires = []",
        "mode = 'non_transactional'",
        "[checks]\nquery='SELECT 1'",
    ] {
        std::fs::write(root.path().join("migrations/1_first.toml"), metadata).unwrap();
        assert_eq!(
            inspect(root.path())["diagnostics"][0]["code"],
            "DB_METADATA_UNSUPPORTED"
        );
    }
    std::fs::remove_file(root.path().join("migrations/1_first.toml")).unwrap();
    let manifest = std::fs::read_to_string(root.path().join("ntnt.toml")).unwrap();
    for path in [
        "../outside",
        "/absolute",
        "C:drive",
        "migrations//child",
        "migrations/./child",
    ] {
        std::fs::write(
            root.path().join("ntnt.toml"),
            manifest.replace(
                "migrations_dir = \"migrations\"",
                &format!("migrations_dir = {path:?}"),
            ),
        )
        .unwrap();
        assert_eq!(inspect(root.path())["diagnostics"][0]["code"], "DB_CONFIG");
    }
}

#[test]
fn configuration_must_be_tables_not_positional_arrays() {
    let root = project();
    let manifest = std::fs::read_to_string(root.path().join("ntnt.toml")).unwrap();
    assert!(manifest.contains("[databases.app]\n"), "{manifest}");
    let first_diagnostic = |manifest: String| {
        std::fs::write(root.path().join("ntnt.toml"), manifest).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["db", "status", "--target", "local", "--json"])
            .env_remove("DB_TARGET")
            .current_dir(root.path())
            .output()
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        report["diagnostics"][0].clone()
    };
    // Serde would read these arrays positionally as struct fields.
    for limits in ["[]", "[90]", "[1, 300]"] {
        let d = first_diagnostic(manifest.replacen(
            "[databases.app]\n",
            &format!("[databases.app]\nlimits = {limits}\n"),
            1,
        ));
        assert_eq!(d["code"], "DB_CONFIG", "{limits}: {d}");
        assert!(
            d["message"]
                .as_str()
                .unwrap()
                .contains("[databases.app.limits] must be a table"),
            "{limits}: {d}"
        );
    }
    // A target entry is a struct too: as an array it would otherwise connect.
    let target = "[databases.app.targets.local]\nconnection_secret = \"DB_TARGET\"\ndatabase = \"target\"\nrole = \"target_role\"\n";
    assert!(manifest.contains(target), "{manifest}");
    let d = first_diagnostic(manifest.replacen(target, "", 1).replacen(
        "[databases.app]\n",
        "[databases.app]\ntargets = { local = [\"DB_TARGET\", \"target\", \"target_role\"] }\n",
        1,
    ));
    assert_eq!(d["code"], "DB_CONFIG", "{d}");
    assert!(
        d["message"]
            .as_str()
            .unwrap()
            .contains("must be TOML tables"),
        "{d}"
    );
}

#[test]
fn time_limits_are_validated_before_connecting() {
    let root = project();
    let manifest = std::fs::read_to_string(root.path().join("ntnt.toml")).unwrap();
    let first_diagnostic = |limits: &str| {
        std::fs::write(
            root.path().join("ntnt.toml"),
            format!("{manifest}[databases.app.limits]\n{limits}\n"),
        )
        .unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["db", "status", "--target", "local", "--json"])
            .env_remove("DB_TARGET")
            .current_dir(root.path())
            .output()
            .unwrap();
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        report["diagnostics"][0].clone()
    };
    // Valid limits pass configuration; the missing secret stops inspection.
    for limits in [
        "statement_seconds = 86400\nmigrator_wait_seconds = 300",
        "statement_seconds = 2\nmigrator_wait_seconds = 1",
    ] {
        let d = first_diagnostic(limits);
        assert_eq!(d["code"], "DB_SECRET", "{limits}: {d}");
    }
    let statement_range = "statement_seconds must be from 2 to 86400 seconds";
    let wait_range = "migrator_wait_seconds must be from 1 to 300 seconds";
    for (limits, expected) in [
        ("statement_seconds = 0", statement_range),
        // One second would end a brief lock wait as a statement timeout,
        // which is not retried, before the 1-second lock timeout fires.
        ("statement_seconds = 1", statement_range),
        ("statement_seconds = 86401", statement_range),
        ("migrator_wait_seconds = 0", wait_range),
        ("migrator_wait_seconds = 301", wait_range),
        ("statement_seconds = 1.5", "statement_seconds"),
        (
            "statement_seconds = \"ntnt346_private_canary\"",
            "statement_seconds",
        ),
        ("deadline_seconds = 600", "migrator_wait_seconds"),
    ] {
        let d = first_diagnostic(limits);
        assert_eq!(d["code"], "DB_CONFIG", "{limits}: {d}");
        let message = d["message"].as_str().unwrap();
        assert!(
            message.contains("[databases.app.limits]") && message.contains(expected),
            "{limits}: {d}"
        );
        assert!(!d.to_string().contains("ntnt346_private_canary"), "{d}");
        let next_action = d["next_action"].as_str().unwrap();
        assert!(
            next_action.contains("statement_seconds 2-86400")
                && next_action.contains("migrator_wait_seconds 1-300"),
            "{d}"
        );
    }
}

/// #432 (cli-08): each subcommand's --help lists only the flags it accepts.
#[test]
fn each_subcommand_help_lists_only_the_flags_it_accepts() {
    let help = |command: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .args(["db", command, "--help"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{command}");
        String::from_utf8(output.stdout).unwrap()
    };
    let common = [
        "--manifest",
        "--database",
        "--target",
        "--json",
        "--out",
        "--object",
    ];
    for (command, accepted, refused) in [
        (
            "status",
            &["--against"][..],
            &["--adopt-through", "--plan", "--require-no-pending"][..],
        ),
        (
            "plan",
            &["--against", "--adopt-through"],
            &["--plan", "--require-no-pending"],
        ),
        (
            "verify",
            &["--against", "--require-no-pending"],
            &["--adopt-through", "--plan"],
        ),
        (
            "migrate",
            &["--plan"],
            &["--against", "--adopt-through", "--require-no-pending"],
        ),
        (
            "reconcile",
            &["--plan"],
            &["--against", "--adopt-through", "--require-no-pending"],
        ),
    ] {
        let text = help(command);
        for flag in common.iter().chain(accepted) {
            assert!(
                text.contains(&format!("{flag} ")) || text.contains(&format!("{flag}\n")),
                "{command} --help lacks {flag}:\n{text}"
            );
        }
        for flag in refused {
            assert!(
                !text.contains(flag),
                "{command} --help lists {flag}:\n{text}"
            );
        }
    }
}

/// #432 (cli-08): a flag a command does not take is refused naming that flag,
/// and such command lines still parse, so the refusal stays a JSON report.
#[test]
fn a_refused_flag_is_named() {
    let root = project();
    std::fs::write(root.path().join("plan.json"), "{}").unwrap();
    for (args, named, not_named) in [
        (
            &["migrate", "--plan", "plan.json", "--against", "plan.json"][..],
            "--against",
            "--adopt-through",
        ),
        (
            &["reconcile", "--plan", "plan.json", "--against", "plan.json"],
            "--against",
            "--adopt-through",
        ),
        (
            &["migrate", "--plan", "plan.json", "--adopt-through", "1"],
            "--adopt-through",
            "--against",
        ),
        (
            &["status", "--adopt-through", "1"],
            "--adopt-through",
            "--against",
        ),
        // #449: the refused flag is reported without also reading an
        // unrelated --against file, so its I/O failure is not reported too.
        (
            &[
                "status",
                "--adopt-through",
                "1",
                "--against",
                "missing.json",
            ],
            "--adopt-through",
            "--against",
        ),
        (
            &["verify", "--adopt-through", "1"],
            "--adopt-through",
            "--against",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
            .arg("db")
            .args(args)
            .args(["--target", "local", "--json"])
            .env_remove("DB_TARGET")
            .current_dir(root.path())
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout)
            .unwrap_or_else(|_| panic!("{args:?}: {}", String::from_utf8_lossy(&output.stderr)));
        let diagnostics = report["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), 1, "{args:?}: {report}");
        let d = &diagnostics[0];
        assert_eq!(d["code"], "DB_CONFIG", "{args:?}: {d}");
        let message = d["message"].as_str().unwrap();
        assert!(
            message.contains(named) && message.contains(args[0]),
            "{args:?}: {d}"
        );
        assert!(!message.contains(not_named), "{args:?}: {d}");
    }
    // plan takes either, not both.
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args([
            "db",
            "plan",
            "--adopt-through",
            "1",
            "--against",
            "plan.json",
        ])
        .args(["--target", "local", "--json"])
        .current_dir(root.path())
        .output()
        .unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let message = report["diagnostics"][0]["message"].as_str().unwrap();
    assert!(
        message.contains("--adopt-through") && message.contains("--against"),
        "{report}"
    );
}

#[test]
fn original_source_migrate_command_remains_available() {
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["migrate", "--help"])
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("--dry-run"));
    assert!(!Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(["db", "migrate"])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn output_never_replaces_an_input_and_reports_a_structured_error() {
    let root = project();
    let original = std::fs::read(root.path().join("ntnt.toml")).unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args([
            "db",
            "plan",
            "--target",
            "local",
            "--json",
            "--out",
            "ntnt.toml",
        ])
        .current_dir(root.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert_eq!(
        std::fs::read(root.path().join("ntnt.toml")).unwrap(),
        original
    );
    let r: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(r["diagnostics"]
        .as_array()
        .unwrap()
        .iter()
        .any(|d| d["code"] == "DB_OUTPUT"));
}
