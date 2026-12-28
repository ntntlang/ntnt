//! `let mut p = players[0]` copies the player. Code that changes only the copy
//! and never uses it again has done nothing, and nothing says so.
//!
//! This works on the serialized syntax tree, so every kind of expression that
//! can read a variable is covered without naming it. Anything that might use
//! the copy keeps it quiet.
use ntnt::ast::Program;
use serde_json::Value;

/// Each such copy: its name and the line that makes it.
pub fn discarded(program: &Program) -> Vec<(String, u64)> {
    let mut found = Vec::new();
    // Names at the top of a file can be used by other files.
    if let Ok(tree) = serde_json::to_value(program) {
        functions(&tree, &mut found);
    }
    found
}

fn children(node: &Value) -> Box<dyn Iterator<Item = &Value> + '_> {
    match node {
        Value::Array(items) => Box::new(items.iter()),
        Value::Object(fields) => Box::new(fields.values()),
        _ => Box::new(std::iter::empty()),
    }
}

/// The outermost functions. One inside another can use its variables.
fn functions(node: &Value, found: &mut Vec<(String, u64)>) {
    if node.get("Function").is_some() || node.get("Lambda").is_some() {
        // A template file sees every variable of the function that renders it.
        let renders = |n: &Value| {
            ["template", "compile", "render"]
                .iter()
                .any(|name| is_name(n, name) || n["MethodCall"]["method"] == *name)
        };
        if !any(node, &renders) {
            copies(node, node, 0, found);
        }
        return;
    }
    children(node).for_each(|child| functions(child, found));
}

fn copies(function: &Value, node: &Value, line: u64, found: &mut Vec<(String, u64)>) {
    let located = node.get("Located");
    let line = located
        .and_then(|l| l["line"].as_u64())
        .filter(|line| *line > 0)
        .unwrap_or(line);
    if let Some(binding) = node.get("Let") {
        let name = binding["name"].as_str().unwrap_or_default();
        if binding["mutable"] == true
            && binding["pattern"].is_null()
            && root(&binding["value"]).is_some()
            && any(function, &|n| changes(n, name))
            && !used(function, name)
        {
            found.push((name.to_string(), line));
        }
    }
    children(node).for_each(|child| copies(function, child, line, found));
}

fn any(node: &Value, test: &dyn Fn(&Value) -> bool) -> bool {
    test(node) || children(node).any(|child| any(child, test))
}

fn is_name(node: &Value, name: &str) -> bool {
    node.get("Identifier").and_then(Value::as_str) == Some(name)
}

/// The variable behind `a`, `a[i]` or `a.b[i]`.
fn root(node: &Value) -> Option<&str> {
    match node.get("Index").or_else(|| node.get("FieldAccess")) {
        Some(access) => root(&access["object"]),
        None => node.get("Identifier")?.as_str(),
    }
}

/// `name[..] = value` or `name.field = value`.
fn changes(node: &Value, name: &str) -> bool {
    node.get("Assign").is_some_and(|assign| {
        let target = &assign["target"];
        target.get("Identifier").is_none() && root(target) == Some(name)
    })
}

/// Whether anything but a change to `name` itself reads it. A change may read
/// the part it replaces, as `p["hp"] = p["hp"] - 1` does.
fn used(node: &Value, name: &str) -> bool {
    if changes(node, name) {
        let assign = &node["Assign"];
        return own_parts_escape(&assign["value"], name) || index_uses(&assign["target"], name);
    }
    is_name(node, name) || children(node).any(|child| used(child, name))
}

fn own_parts_escape(value: &Value, name: &str) -> bool {
    if value.get("Index").is_some() || value.get("FieldAccess").is_some() {
        return index_uses(value, name);
    }
    if let Some(binary) = value.get("Binary") {
        return own_parts_escape(&binary["left"], name) || own_parts_escape(&binary["right"], name);
    }
    used(value, name)
}

/// Whether an index inside `a[i][j]` uses `name`.
fn index_uses(node: &Value, name: &str) -> bool {
    if let Some(index) = node.get("Index") {
        return used(&index["index"], name) || index_uses(&index["object"], name);
    }
    if let Some(field) = node.get("FieldAccess") {
        return index_uses(&field["object"], name);
    }
    node.get("Identifier").is_none() && used(node, name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(body: &str) -> Vec<(String, u64)> {
        let source = format!("fn f(players, i) {{\n{body}\n}}");
        let tokens = ntnt::lexer::Lexer::new(&source).collect();
        discarded(&ntnt::parser::Parser::new(tokens).parse().unwrap())
    }

    #[test]
    fn a_change_to_an_unused_copy_is_found() {
        for body in [
            "let mut p = players[0]\np[\"x\"] = 1",
            "let mut p = players[i][\"pos\"]\np[\"x\"] = 1\np[\"y\"] = i",
            "let mut p = players\np[i] = 1\nreturn i",
            "let mut p = players[0]\np[\"hp\"] = p[\"hp\"] - i",
            "let mut p = players[0]\nif i > 1 { p[\"x\"] = 1 }",
            "let mut p = players.first\np.x = 1",
        ] {
            assert_eq!(found(body), [("p".to_string(), 2)], "{body}");
        }
    }

    #[test]
    fn a_copy_that_is_used_is_not() {
        for body in [
            "let mut p = players[0]\np[\"x\"] = 1\nreturn p",
            "let mut p = players[0]\np[\"x\"] = 1\np",
            "let mut p = players[0]\np[\"x\"] = 1\nsave(p[\"x\"])",
            "let mut p = players[0]\np[\"x\"] = 1\nplayers[0] = p",
            "let mut p = players[0]\np[\"x\"] = save(p[\"y\"])",
            "let mut p = players[0]\np[\"x\"] = p",
            "let mut p = players[0]\np[p[\"n\"]] = 1",
            "let mut p = players[0]\np[\"x\"] = 1\nlet s = \"#{p}\"",
            "let mut p = players[0]\np[\"x\"] = 1\nspawn(fn() { print(p) })",
            "let mut p = players[0]\np[\"x\"] = 1\ntemplate(\"v.html\", map {})",
            "let mut p = players[0]\np[\"x\"] = 1\nrender(i, map {})",
            "let mut p = players[0]\np[\"x\"] = 1\n\"v.html\".template(map {})",
            // Not a copy of something else, and not a change.
            "let mut p = map {}\np[\"x\"] = 1",
            "let mut p = players[0]\np = players[1]",
            "let p = players[0]",
        ] {
            assert_eq!(found(body), [], "{body}");
        }
    }
}
