//! Importing structs, enums and type aliases from another file (#744).
use std::path::Path;
use std::process::Command;

fn ntnt(dir: &Path, args: &[&str]) -> (bool, String) {
    let output = Command::new(env!("CARGO_BIN_EXE_ntnt"))
        .args(args)
        .current_dir(dir)
        .env_remove("NTNT_LINT_MODE")
        .env_remove("NTNT_STRICT")
        .env("NTNT_TYPE_MODE", "strict")
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8(text).expect("UTF-8 output"),
    )
}

/// The three ways a file can export a declaration.
fn shapes() -> [(&'static str, String); 3] {
    let plain = r#"
struct User { name: String, age: Int }
impl User { invariant age >= 0 }
enum Shape { Dot, Circle(Int) }
type UserId = Int
fn new_user(name: String) -> User { return User { name: name, age: 1 } }
let limit = 5
"#;
    let mut exported = plain.to_string();
    for word in ["struct", "enum", "type", "fn", "let"] {
        exported = exported.replace(&format!("\n{word} "), &format!("\nexport {word} "));
    }
    let list = format!("{plain}export {{ User, Shape, UserId, new_user, limit }}\n");
    [
        ("export", exported),
        ("list", list),
        ("implicit", plain.to_string()),
    ]
}

fn project(files: &[(&str, &str)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for (name, source) in files {
        std::fs::write(dir.path().join(name), source).unwrap();
    }
    dir
}

#[test]
fn imported_types_run_and_pass_lint() {
    let main = r#"
import { User, Shape, UserId, new_user } from "./types.tnt"
fn greet(user: User) -> String { return "hi " + user.name }
fn next(id: UserId) -> UserId { return id + 1 }
fn size(shape: Shape) -> Int {
    return match shape {
        Shape::Dot => 0,
        Shape::Circle(radius) => radius,
    }
}
print(greet(User { name: "Ada", age: 36 }))
print(greet(new_user("Grace")))
print([next(1), size(Shape::Dot), size(Shape::Circle(4))])
print(is_err(try { User { name: "Bad", age: 0 - 1 } }))
"#;
    for (shape, types) in shapes() {
        let dir = project(&[("types.tnt", &types), ("main.tnt", main)]);
        let (ok, output) = ntnt(dir.path(), &["run", "main.tnt"]);
        assert!(ok, "{shape}: {output}");
        assert!(
            output.contains("hi Ada\nhi Grace\n[2, 0, 4]\ntrue"),
            "{shape}: {output}"
        );
        let (ok, output) = ntnt(dir.path(), &["lint", "main.tnt"]);
        assert!(ok, "{shape}: {output}");
        for problem in ["Unused import", "not exported", "type_check"] {
            assert!(!output.contains(problem), "{shape}: {output}");
        }
    }
}

#[test]
fn lint_checks_the_fields_of_an_imported_struct() {
    let main = r#"
import { User, UserId } from "./types.tnt"
fn age(user: User) -> Int { return user.name }
fn label(id: UserId) -> String { return id }
let user = User { name: 5, age: 1 }
"#;
    for (shape, types) in shapes() {
        let dir = project(&[("types.tnt", &types), ("main.tnt", main)]);
        let (ok, output) = ntnt(dir.path(), &["lint", "main.tnt"]);
        assert!(!ok, "{shape}: {output}");
        for problem in [
            "'age': expected Int but body returns String",
            "'label': expected String but body returns Int",
            "'name'",
        ] {
            assert!(output.contains(problem), "{shape}: {problem}: {output}");
        }
    }
}

#[test]
fn an_import_that_fails_is_reported_by_run_and_lint() {
    for (import, expected) in [
        (
            "import { Usr } from \"./types.tnt\"",
            "'Usr' is not exported",
        ),
        ("import { Usr } from \"./types.tnt\"", "Did you mean: User?"),
        (
            "import { User as Person } from \"./types.tnt\"",
            "'User' is a type, so it can't be renamed to 'Person'",
        ),
    ] {
        for (shape, types) in shapes() {
            let dir = project(&[("types.tnt", &types), ("main.tnt", import)]);
            for command in ["run", "lint"] {
                let (ok, output) = ntnt(dir.path(), &[command, "main.tnt"]);
                assert!(!ok, "{command} {shape} {import}: {output}");
                assert!(
                    output.contains(expected),
                    "{command} {shape} {import}: {output}"
                );
            }
        }
    }
}

/// Everything a file can export without `export`, and names lint can't be sure
/// about, must not be called missing.
#[test]
fn lint_does_not_report_an_import_that_works() {
    let (_, types) = &shapes()[2];
    let middle = r#"
import { User, new_user as make } from "./types.tnt"
import { parse_json } from "std/json"
import "./types.tnt" as people
export { User }
let [first, second] = [1, 2]
let { letter } = map { "letter": "z" }
enum Color { Red, Rgb(Int) }
impl User { fn shout(self) { return self.name + "!" } }
"#;
    let everything = "import * from \"./types.tnt\"\n";
    let main = r#"
import { User, make, people, first, second, letter, Red, Rgb, Color, shout } from "./middle.tnt"
import { limit } from "./everything.tnt"
import { greet } from "./libraries.tnt"
import { UserId as id_type_or_value } from "./values.tnt"
let user: User = make("Ada")
print([user.name, letter, shout(user), greet()])
print([people.limit, first, second, limit, id_type_or_value])
print([Red, Rgb(1), Color::Red])
"#;
    let dir = project(&[
        ("types.tnt", types),
        ("middle.tnt", middle),
        ("everything.tnt", everything),
        ("libraries.tnt", "libs(\"./lib\")\n"),
        ("values.tnt", "type UserId = Int\nlet UserId = 7\n"),
        ("main.tnt", main),
    ]);
    std::fs::create_dir(dir.path().join("lib")).unwrap();
    std::fs::write(
        dir.path().join("lib/greeting.tnt"),
        "fn greet() { return \"hi\" }\n",
    )
    .unwrap();
    let (ok, output) = ntnt(dir.path(), &["run", "main.tnt"]);
    assert!(ok, "{output}");
    let (_, output) = ntnt(dir.path(), &["lint", "main.tnt"]);
    assert!(!output.contains("not exported"), "{output}");
    assert!(!output.contains("renamed"), "{output}");
}

/// Like a function or variable, a type inside a block stays there.
#[test]
fn a_type_inside_a_block_is_not_exported() {
    let types = "if true { struct Hidden { name: String } }\nstruct Shown { name: String }\n";
    for (name, expected) in [("Hidden", false), ("Shown", true)] {
        let main = format!("import {{ {name} }} from \"./types.tnt\"\nprint(1)\n");
        let dir = project(&[("types.tnt", types), ("main.tnt", &main)]);
        for command in ["run", "lint"] {
            let (ok, output) = ntnt(dir.path(), &[command, "main.tnt"]);
            assert_eq!(ok, expected, "{command} {name}: {output}");
            let reported = output.contains(&format!("'{name}' is not exported"));
            assert_eq!(reported, !expected, "{command} {name}: {output}");
        }
    }
}

#[test]
fn lint_checks_exported_functions_and_calls_from_other_files() {
    for (shape, library) in [
        (
            "export",
            "export fn double(n: Int) -> Int { return n * 2 }\nexport fn label() { return \"x\" }\n",
        ),
        (
            "list",
            "fn double(n: Int) -> Int { return n * 2 }\nfn label() { return \"x\" }\nexport { double, label }\n",
        ),
    ] {
        let main = r#"
import { double, label } from "./library.tnt"
print(double("x"))
print(double(label()))
print(double(2))
"#;
        let dir = project(&[("library.tnt", library), ("main.tnt", main)]);
        let (ok, output) = ntnt(dir.path(), &["lint", "main.tnt"]);
        assert!(!ok, "{shape}: {output}");
        assert_eq!(
            output.matches("of 'double': expected Int but got String").count(),
            2,
            "{shape}: {output}"
        );
    }
}

#[test]
fn lint_knows_the_types_of_imported_variables() {
    let library = r#"
let count = 1
let name = "ada"
let [first, second] = [1, 2]
let mut later = None
fn fill() { later = "text" }
let maybe = Some(1)
fn inspect() { if maybe != None { print(maybe + 1) } }
"#;
    let exported = library.replace("\nlet ", "\nexport let ");
    for (import, prefix) in [
        (
            "import { count, name as who, first, later, maybe } from",
            "",
        ),
        ("import * from", "let who = name\n"),
    ] {
        for library in [library, &exported] {
            let right = format!(
                r#"
{import} "./library.tnt"
{prefix}fn twice(n: Int) -> Int {{ return n * 2 }}
let total: Int = count
print(twice(first))
print(who == "ada")
if later != None {{ print(twice(later)) }}
let copy: Int? = maybe
"#
            );
            let wrong = format!("{right}let text: String = count\nprint(twice(who))\n");
            let dir = project(&[
                ("library.tnt", library),
                ("right.tnt", &right),
                ("wrong.tnt", &wrong),
            ]);
            let (ok, output) = ntnt(dir.path(), &["lint", "right.tnt"]);
            assert!(ok && !output.contains("type_check"), "{right}: {output}");
            let (ok, output) = ntnt(dir.path(), &["lint", "wrong.tnt"]);
            assert!(!ok, "{wrong}: {output}");
            for problem in [
                "'text' declared as String but initialized with Int",
                "of 'twice': expected Int but got String",
            ] {
                assert!(output.contains(problem), "{wrong}: {problem}: {output}");
            }
        }
    }
}

/// The value another file gets can have another type than the declaration.
#[test]
fn lint_does_not_guess_the_type_of_an_imported_variable_that_changes() {
    for library in [
        "let mut value = 1\nvalue = \"text\"",
        "let value = 1\nlet mut value = \"text\"",
        "let value = 1\nlet value = \"text\"",
        "let value = 1\nvalue = \"text\"",
        "let value = 1\nfn change() { value = \"text\" }\nchange()",
        "let value = 1\nimport * from \"./other.tnt\"",
        "let [value, rest] = [1, 2]\nlet mut [value, rest] = [\"text\", \"b\"]",
    ] {
        for import in [
            "import { value } from \"./library.tnt\"",
            "import * from \"./library.tnt\"",
            "import * from \"./first.tnt\"\nimport * from \"./library.tnt\"",
        ] {
            let main = format!("{import}\nlet text: String = value\nprint(text)\n");
            let dir = project(&[
                ("library.tnt", library),
                ("first.tnt", "let value = 1\n"),
                ("other.tnt", "let value = \"text\"\n"),
                ("main.tnt", &main),
            ]);
            let (ok, output) = ntnt(dir.path(), &["run", "main.tnt"]);
            assert!(ok && output.ends_with("text\n"), "{library}: {output}");
            let (_, output) = ntnt(dir.path(), &["lint", "main.tnt"]);
            assert!(
                !output.contains("Type mismatch"),
                "{library}\n{main}{output}"
            );
        }
    }
}
