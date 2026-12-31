//! Check direct server actions without evaluating any user code.
use crate::ast::{Expression, UnaryOp};
use crate::interpreter::Value;
use crate::lexer::{Token, TokenKind};
use crate::stdlib::auth::{
    auth_option_suggestion, parse_auth_provider, parse_enable_auth_args, AUTH_OPTIONS,
};
use std::collections::HashMap;

pub struct CallDiagnostic {
    pub line: usize,
    pub column: usize,
    pub message: String,
    pub hint: String,
}

impl CallDiagnostic {
    pub(super) fn in_interpolation(&mut self, outer: &Token, expression: &str) {
        // The lexer retains the outer token, not individual interpolation spans.
        // Anchor ambiguous or transformed expressions to the enclosing string.
        let mut offsets = outer.lexeme.match_indices(expression);
        let (Some((offset, _)), None) = (offsets.next(), offsets.next()) else {
            self.line = outer.line;
            self.column = outer.column;
            return;
        };
        let prefix = &outer.lexeme[..offset];
        if self.line == 1 {
            self.column += prefix.rsplit_once('\n').map_or_else(
                || outer.column - 1 + prefix.chars().count(),
                |(_, tail)| tail.chars().count(),
            );
        }
        self.line += outer.line - 1 + prefix.matches('\n').count();
    }
}

fn error(at: &Token, message: String, hint: String) -> CallDiagnostic {
    CallDiagnostic {
        line: at.line,
        column: at.column,
        message,
        hint,
    }
}

// Only used for positions: commas in strings, nested calls and containers
// must not move a diagnostic to a different argument or option.
fn parts(tokens: &[Token]) -> impl Iterator<Item = &[Token]> {
    let mut depth = 0;
    tokens.split(move |token| match token.kind {
        TokenKind::LeftParen | TokenKind::LeftBrace | TokenKind::LeftBracket => {
            depth += 1;
            false
        }
        TokenKind::RightParen | TokenKind::RightBrace | TokenKind::RightBracket => {
            depth -= 1;
            false
        }
        TokenKind::Comma => depth == 0,
        _ => false,
    })
}

// Never invoke a function or resolve a variable. Array members whose values
// are unknown cannot invalidate the types of their literal siblings.
fn literal(expr: &Expression) -> Option<Value> {
    literal_value(expr, false)
}

fn literal_value(expr: &Expression, provider: bool) -> Option<Value> {
    match expr {
        Expression::Integer(n) => Some(Value::Int(*n)),
        Expression::Float(n) => Some(Value::Float(*n)),
        Expression::Bool(b) => Some(Value::Bool(*b)),
        Expression::String(s) => Some(Value::String(s.clone())),
        Expression::Unit => Some(Value::Unit),
        Expression::Unary {
            operator: UnaryOp::Neg,
            operand,
        } => match operand.as_ref() {
            Expression::Integer(n) => n.checked_neg().map(Value::Int),
            Expression::Float(n) => Some(Value::Float(-n)),
            _ => None,
        },
        Expression::Array(items) => Some(Value::array(items.iter().filter_map(literal).collect())),
        Expression::MapLiteral(pairs) => {
            const REQUIRED: [&str; 4] = ["name", "client_id", "authorize_url", "token_url"];
            let mut fields = HashMap::new();
            // Last write wins, including integer keys and their text equivalents.
            // A computed key can replace any earlier field, but not a later one.
            for (k, v) in pairs.iter().rev() {
                let key = match literal(k) {
                    Some(Value::String(s)) => s,
                    Some(Value::Int(n)) => n.to_string(),
                    _ => {
                        if provider {
                            // A dynamic key could supply a required field or marker.
                            for name in REQUIRED {
                                fields
                                    .entry(name.to_owned())
                                    .or_insert_with(|| Value::String("dynamic".into()));
                            }
                            fields.entry("_provider".into()).or_insert(Value::Unit);
                        }
                        break;
                    }
                };
                let required = provider && REQUIRED.contains(&key.as_str());
                fields.entry(key).or_insert_with(|| {
                    literal(v).unwrap_or_else(|| {
                        if required {
                            Value::String("dynamic".into())
                        } else {
                            Value::Unit
                        }
                    })
                });
            }
            Some(Value::Map(fields))
        }
        _ => None,
    }
}

fn providers(expr: &Expression, source: &[Token], issues: &mut Vec<CallDiagnostic>) {
    let Some(at) = source.first() else { return };
    let hint = "Use oauth() to build providers, or [] for local-only auth.";
    if let Expression::Array(items) = expr {
        let Some(open) = source.iter().position(|t| t.kind == TokenKind::LeftBracket) else {
            return;
        };
        for (idx, (item, entry)) in items.iter().zip(parts(&source[open + 1..])).enumerate() {
            if let Some(value) = literal_value(item, true) {
                if let Err(err) = parse_auth_provider(idx, &value) {
                    issues.push(error(
                        entry.first().unwrap_or(at),
                        err.to_string(),
                        hint.into(),
                    ));
                }
            }
        }
    } else if let Some(value) = literal_value(expr, true) {
        if matches!(&value, Value::Map(map) if map.contains_key("_provider")) {
            if let Err(err) = parse_auth_provider(0, &value) {
                issues.push(error(at, err.to_string(), hint.into()));
            }
        } else {
            issues.push(error(
                at,
                "enable_auth() requires a provider or provider array".into(),
                hint.into(),
            ));
        }
    }
}

fn options(
    pairs: &[(Expression, Expression)],
    source: &[Token],
    combined: bool,
    issues: &mut Vec<CallDiagnostic>,
) {
    let Some(open) = source.iter().position(|t| t.kind == TokenKind::LeftBrace) else {
        return;
    };
    let mut last = HashMap::new();
    let mut computed = None;
    for (i, (key, _)) in pairs.iter().enumerate() {
        if let Expression::String(key) = key {
            last.insert(key.as_str(), i);
        } else if !matches!(literal(key), Some(Value::Int(_))) {
            computed = Some(i);
        }
    }
    if combined && !last.contains_key("providers") {
        if computed.is_some() {
            return;
        }
        issues.push(error(
            &source[0],
            "enable_auth() config map requires providers".into(),
            r#"Add "providers": [] for local-only auth."#.into(),
        ));
    }
    for (i, ((key, value), entry)) in pairs.iter().zip(parts(&source[open + 1..])).enumerate() {
        let Some(at) = entry.first() else { continue };
        if let Some(Value::Int(n)) = literal(key) {
            issues.push(error(
                at,
                format!("enable_auth() unknown option {n}"),
                "Use a named option from ntnt docs enable_auth.".into(),
            ));
        }
        let Expression::String(key) = key else {
            continue;
        };
        if last[key.as_str()] != i {
            continue;
        }
        if combined && key == "providers" {
            if !computed.is_some_and(|n| n > i) {
                providers(value, entry, issues);
            }
            continue;
        }
        if !AUTH_OPTIONS.contains(&key.as_str()) {
            let hint = if key == "login_url" {
                "Use login_page to toggle the built-in page, or success_url for the post-login redirect.".into()
            } else {
                auth_option_suggestion(key)
                    .map(|s| format!("Did you mean {s:?}?"))
                    .unwrap_or_else(|| "See ntnt docs enable_auth for supported options.".into())
            };
            issues.push(error(
                at,
                format!("enable_auth() unknown option {key:?}"),
                hint,
            ));
            continue;
        }
        // Later computed keys may replace a literal. The runtime also prefers
        // canonical redirect keys over their aliases regardless of order.
        let canonical = match key.as_str() {
            "after_login" => Some("success_url"),
            "after_failure" => Some("failure_url"),
            "after_logout" => Some("logout_url"),
            _ => None,
        };
        if computed.is_some_and(|n| n > i)
            || canonical.is_some_and(|k| computed.is_some() || last.contains_key(k))
        {
            continue;
        }
        let Some(value) = literal(value) else {
            continue;
        };
        let options = Value::Map(HashMap::from([(key.clone(), value)]));
        if let Err(err) = parse_enable_auth_args(&[Value::array(vec![]), options]) {
            issues.push(error(
                at,
                err.to_string(),
                format!("Check {key:?} against ntnt docs enable_auth."),
            ));
        }
    }
}

// The parser supplies the first argument's original tokens from the left
// of a pipe or from the argument list, including for the one-map shorthand.
pub(super) fn check_first(args: &[Expression], source: &[Token], issues: &mut Vec<CallDiagnostic>) {
    if !(1..=3).contains(&args.len()) {
        return;
    }
    if let [Expression::MapLiteral(pairs)] = args {
        let has = |name: &str| {
            pairs
                .iter()
                .any(|(k, _)| matches!(k, Expression::String(s) if s == name))
        };
        if has("providers") || !has("_provider") {
            options(pairs, source, true, issues);
            return;
        }
    }
    providers(&args[0], source, issues);
}

pub(super) fn check(
    args: &[Expression],
    tokens: &[Token],
    before: &[Token],
    issues: &mut Vec<CallDiagnostic>,
) {
    // finish_call precedes pipe desugaring. A leading pipe supplies the
    // provider, even if the callee or entire call is parenthesized.
    let piped = before
        .iter()
        .rev()
        .skip_while(|t| t.kind == TokenKind::RightParen)
        .skip(1)
        .find(|t| t.kind != TokenKind::LeftParen)
        .is_some_and(|t| t.kind == TokenKind::PipeArrow);
    let arity = args.len() + usize::from(piped);
    // Other arities fall through to ordinary lookup, not the server action.
    if !(1..=3).contains(&arity) {
        return;
    }
    for (i, (arg, source)) in args
        .iter()
        .zip(parts(&tokens[1..tokens.len() - 1]))
        .enumerate()
    {
        let Some(at) = source.first() else { continue };
        match (i + usize::from(piped), arg) {
            (0, _) => check_first(args, source, issues),
            (1, Expression::String(name)) => {
                if let Err(err) =
                    parse_enable_auth_args(&[Value::array(vec![]), Value::String(name.clone())])
                {
                    issues.push(error(
                        at,
                        err.to_string(),
                        "Choose a supported auth preset or supply an options map.".into(),
                    ));
                }
            }
            (1, Expression::MapLiteral(_)) if arity == 3 => issues.push(error(
                at,
                "enable_auth() cannot combine an options map and overrides".into(),
                "Merge the maps or pass a preset as the second argument.".into(),
            )),
            (_, Expression::MapLiteral(pairs)) => options(pairs, source, false, issues),
            (1, _) if literal(arg).is_some() => issues.push(error(
                at,
                "enable_auth() requires a preset or options map here".into(),
                "Use a preset name or map { ... }.".into(),
            )),
            (2, _) if literal(arg).is_some() => issues.push(error(
                at,
                "enable_auth() overrides must be a map".into(),
                "Pass map { ... } after the preset.".into(),
            )),
            _ => {}
        }
    }
}
