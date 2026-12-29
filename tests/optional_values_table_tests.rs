//! What common operations do with `Some`, `None`, `Ok` and `Err`, as a table
//! (#700). A function that takes values has to choose: use the one inside, take
//! `None` as nothing, or stop with an error. Losing the value or writing
//! NTNT's own text for it is what the table is there to prevent.
//!
//! To add an operation, put it in `tests/fixtures/optional-values.toml` without
//! results. The test prints what it does.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Command;

#[path = "support/bounded_output.rs"]
mod bounded_output;
use bounded_output::BoundedOutput;

#[derive(serde::Deserialize)]
struct Table {
    op: Vec<Op>,
}

/// `code` prints what happens to `v`, which holds `value` as it is or wrapped.
#[derive(serde::Deserialize)]
struct Op {
    name: String,
    value: String,
    #[serde(default)]
    import: String,
    code: String,
    #[serde(default)]
    results: BTreeMap<String, String>,
}

/// Each way to wrap `value`, by its name in the table.
fn wrapped(value: &str) -> [(&'static str, String); 5] {
    [
        ("plain", value.to_string()),
        ("some", format!("Some({value})")),
        ("none", "None".to_string()),
        ("ok", format!("Ok({value})")),
        ("err", "Err(\"boom\")".to_string()),
    ]
}

impl Op {
    fn run(&self, value: &str, strict: bool) -> String {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.path().join(name), text).unwrap();
        write("text.html", "[{{v}}]");
        write("if.html", "{{#if v}}yes{{#else}}no{{/if}}");
        write("for.html", "{{#for x in v}}<{{x}}>{{/for}}");
        write("filter.html", "{{v | uppercase}}");
        write(
            "app.tnt",
            &format!(
                "{}\nfn source() {{ return {value} }}\nlet v = source()\n{}\n",
                self.import, self.code
            ),
        );
        let mut command = Command::new(env!("CARGO_BIN_EXE_ntnt"));
        command.args(["run", "app.tnt"]).current_dir(dir.path());
        for (name, _) in std::env::vars().filter(|(name, _)| name.starts_with("NTNT_")) {
            command.env_remove(name);
        }
        if strict {
            command.env("NTNT_TYPE_MODE", "strict");
        }
        let out = command.bounded_output();
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        let log = text(&out.stderr);
        if !out.status.success() {
            let message = log.lines().find_map(|l| l.trim_start().strip_prefix("= "));
            return format!("error: {}", message.unwrap_or(&log).trim());
        }
        let printed = text(&out.stdout);
        let printed = printed.split_whitespace().collect::<Vec<_>>().join(" ");
        if !log.contains("[WARN]") {
            printed
        } else if strict {
            format!("{printed} [warns]")
        } else if self.run(value, true).starts_with("error: ") {
            format!("{printed} [warns, stops in strict mode]")
        } else {
            format!("{printed} [warns]")
        }
    }
}

#[test]
fn every_operation_does_what_the_table_says() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/optional-values.toml");
    let table: Table = toml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
    let next = std::sync::atomic::AtomicUsize::new(0);
    let wrong = std::sync::Mutex::new(BTreeMap::new());
    std::thread::scope(|scope| {
        for _ in 0..std::thread::available_parallelism().map_or(4, usize::from) {
            scope.spawn(|| loop {
                let at = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let Some(op) = table.op.get(at) else {
                    return;
                };
                for (how, value) in wrapped(&op.value) {
                    let got = op.run(&value, false);
                    if op.results.get(how) != Some(&got) {
                        let line = format!("{how} = {}", serde_json::to_string(&got).unwrap());
                        let mut wrong = wrong.lock().unwrap();
                        let lines: &mut Vec<String> = wrong.entry(at).or_default();
                        lines.push(line);
                    }
                }
            });
        }
    });
    let wrong: Vec<String> = wrong
        .into_inner()
        .unwrap()
        .iter()
        .map(|(at, lines)| format!("{}\n  {}", table.op[*at].name, lines.join("\n  ")))
        .collect();
    assert!(wrong.is_empty(), "these differ:\n{}", wrong.join("\n"));
}
