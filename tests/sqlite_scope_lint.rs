//! `sqlite_sql_mentions_scope_id`: every SQL statement in `src/store/sqlite/*.rs` stays in
//! its handle's scope (plan Task 3, review focus 4).
//!
//! A SQLite database holds one scope and has no session settings, so each statement filters
//! on the scope itself: by convention the scope is bound as `?1`. This lint reads the source
//! (string literals, with the pieces of one `concat!` read as one statement) and fails when:
//!
//! - a statement names a scoped table (`FROM`/`JOIN`/`UPDATE`) more often than it says
//!   `scope_id = ?1`, so some table reference (a join, a subquery) is unfiltered;
//! - an `INSERT INTO` a scoped table has no `scope_id` in its column list;
//! - a statement that uses `?1` for the scope still holds an anonymous `?`: sqlx numbers
//!   anonymous parameters on their own, so `WHERE scope_id = ?1 AND id = ?` binds the id to
//!   the scope's slot;
//! - a `sqlx::query*` call on a literal binds a different number of values than its
//!   highest `?N`, or a scoped one does not bind the scope first.
//!
//! A literal marked `/* unscoped: … */` (the `scopes`, `scope_keys`, `token_grants` and
//! server-level `tokens` statements) is exempt. Statements built with `format!` (the archive)
//! are out of the lint's reach and are reviewed by hand. The scoped tables are read from the
//! SQLite migrations: every table with a `<table>_scope_required` trigger.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

/// One string literal: its span in the file and its body's span.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Lit {
    start: usize,
    end: usize,
    body: (usize, usize),
}

fn ident_char(c: u8) -> bool {
    c.is_ascii_alphanumeric() || c == b'_'
}

/// The string literals of a Rust source file (comments and char literals skipped).
fn literals(src: &str) -> Vec<Lit> {
    let b = src.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i..].starts_with(b"//") {
            i = src[i..].find('\n').map_or(b.len(), |n| i + n);
            continue;
        }
        if b[i..].starts_with(b"/*") {
            let mut depth = 1;
            i += 2;
            while depth > 0 && i < b.len() {
                if b[i..].starts_with(b"/*") {
                    depth += 1;
                    i += 2;
                } else if b[i..].starts_with(b"*/") {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        let word_start = i == 0 || !ident_char(b[i - 1]);
        if word_start && (b[i] == b'r' || b[i..].starts_with(b"br")) {
            let mut j = i + if b[i] == b'b' { 2 } else { 1 };
            let hashes = b[j..].iter().take_while(|&&c| c == b'#').count();
            j += hashes;
            if j < b.len() && b[j] == b'"' {
                let close = format!("\"{}", "#".repeat(hashes));
                let body = j + 1;
                let at = body + src[body..].find(&close).expect("raw string closes");
                out.push(Lit {
                    start: i,
                    end: at + close.len(),
                    body: (body, at),
                });
                i = at + close.len();
                continue;
            }
        }
        if b[i] == b'"' {
            let mut j = i + 1;
            while b[j] != b'"' {
                j += if b[j] == b'\\' { 2 } else { 1 };
            }
            out.push(Lit {
                start: i,
                end: j + 1,
                body: (i + 1, j),
            });
            i = j + 1;
            continue;
        }
        if b[i] == b'\'' {
            // A char literal ('x', '\n', '\''), else a lifetime.
            if i + 2 < b.len() && b[i + 1] != b'\\' && b[i + 2] == b'\'' {
                i += 3;
                continue;
            }
            if i + 1 < b.len() && b[i + 1] == b'\\' {
                i += 2 + src[i + 2..].find('\'').expect("char literal closes") + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// The index just after the parenthesis that closes the one opened before `open`.
fn close_paren(src: &str, lits: &[Lit], open: usize) -> usize {
    let b = src.as_bytes();
    let (mut depth, mut j) = (1, open);
    while depth > 0 {
        if let Some(l) = lits.iter().find(|l| l.start == j) {
            j = l.end;
            continue;
        }
        match b[j] {
            b'(' => depth += 1,
            b')' => depth -= 1,
            _ => {}
        }
        j += 1;
    }
    j
}

/// One statement: a literal, or the literals of one `concat!(…)`.
struct Stmt {
    start: usize,
    end: usize,
    text: String,
    /// Zero-argument macros (`task_cols!()`) invoked inside it.
    macros: Vec<String>,
    /// Whether it invokes a macro that takes arguments (its text is not all here).
    opaque: bool,
}

fn statements(src: &str, lits: &[Lit]) -> Vec<Stmt> {
    let mut used: BTreeSet<usize> = BTreeSet::new();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(n) = src[from..].find("concat!(") {
        let open = from + n + "concat!(".len();
        from = open;
        if lits.iter().any(|l| l.start < open && open < l.end) {
            continue;
        }
        let end = close_paren(src, lits, open);
        let inner: Vec<&Lit> = lits
            .iter()
            .filter(|l| l.start >= open && l.end <= end && !used.contains(&l.start))
            .collect();
        if inner.is_empty() {
            continue;
        }
        let mut gaps = String::new();
        let mut at = open;
        for l in &inner {
            gaps.push_str(&src[at..l.start]);
            at = l.end;
            used.insert(l.start);
        }
        gaps.push_str(&src[at..end]);
        let mut macros = Vec::new();
        let mut opaque = false;
        for (k, _) in gaps.match_indices("!(") {
            let name: String = gaps[..k]
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            if name == "concat" || name.is_empty() {
                continue;
            }
            if gaps[k + 2..].starts_with(')') {
                macros.push(name);
            } else {
                opaque = true;
            }
        }
        out.push(Stmt {
            start: open - "concat!(".len(),
            end,
            text: inner
                .iter()
                .map(|l| &src[l.body.0..l.body.1])
                .collect::<Vec<_>>()
                .join(" "),
            macros,
            opaque: opaque || gaps.contains('$'),
        });
    }
    for l in lits {
        if !used.contains(&l.start) {
            out.push(Stmt {
                start: l.start,
                end: l.end,
                text: src[l.body.0..l.body.1].to_string(),
                macros: Vec::new(),
                opaque: false,
            });
        }
    }
    out.sort_by_key(|s| s.start);
    out
}

/// The bodies of the zero-argument `macro_rules!` of a file, as statement text.
fn macro_bodies(src: &str, lits: &[Lit], out: &mut BTreeMap<String, (String, Vec<String>)>) {
    let mut from = 0;
    while let Some(n) = src[from..].find("macro_rules! ") {
        let at = from + n + "macro_rules! ".len();
        from = at;
        let name: String = src[at..]
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        let rest = &src[at..];
        let Some(arm) = rest.find("() => {") else {
            continue;
        };
        if rest[..arm].contains("=>") {
            continue;
        }
        let body_start = at + arm + "() => {".len();
        let body_end = body_start + src[body_start..].find("\n    };").expect("macro arm ends");
        let inside: Vec<Lit> = lits.iter().copied().filter(|l| l.end <= body_end).collect();
        let stmts: Vec<Stmt> = statements(&src[..body_end], &inside)
            .into_iter()
            .filter(|s| s.start >= body_start)
            .collect();
        let text = stmts
            .iter()
            .map(|s| s.text.as_str())
            .collect::<Vec<_>>()
            .join(" ");
        let macros = stmts.iter().flat_map(|s| s.macros.clone()).collect();
        out.insert(name, (text, macros));
    }
}

/// `text` with the zero-argument macros it invokes appended (recursively).
fn expanded(
    text: &str,
    macros: &[String],
    bodies: &BTreeMap<String, (String, Vec<String>)>,
) -> Option<String> {
    let mut out = text.to_string();
    for m in macros {
        let (body, inner) = bodies.get(m)?;
        out.push(' ');
        out.push_str(&expanded(body, inner, bodies)?);
    }
    Some(out)
}

/// `(keyword, table)` for each `FROM`/`JOIN`/`UPDATE`/`INTO <table>` in `sql`.
fn table_refs(sql: &str) -> Vec<(&'static str, &str, usize)> {
    let b = sql.as_bytes();
    let mut out = Vec::new();
    for kw in ["FROM", "JOIN", "UPDATE", "INTO"] {
        for (k, _) in sql.match_indices(kw) {
            let before_ok = k == 0 || !ident_char(b[k - 1]);
            let after = k + kw.len();
            if !before_ok || after >= b.len() || !b[after].is_ascii_whitespace() {
                continue;
            }
            let t0 = after + sql[after..].len() - sql[after..].trim_start().len();
            let t1 = t0
                + sql[t0..]
                    .bytes()
                    .take_while(|&c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == b'_')
                    .count();
            if t1 > t0 {
                out.push((kw, &sql[t0..t1], t1));
            }
        }
    }
    out
}

/// How many times `sql` filters on the scope: `scope_id = ?1` (any alias), not `?10`.
fn scope_filters(sql: &str) -> usize {
    let mut filters = 0;
    let mut rest = sql;
    while let Some((start, _)) = rest.match_indices("scope_id").next() {
        let after_name = &rest[start + "scope_id".len()..];
        let after_space = after_name.trim_start();
        if let Some(after_equals) = after_space.strip_prefix('=') {
            let after_equals = after_equals.trim_start();
            if let Some(after_scope) = after_equals.strip_prefix("?1")
                && !after_scope.starts_with(|c: char| c.is_ascii_digit())
            {
                filters += 1;
            }
        }
        rest = &rest[start + "scope_id".len()..];
    }
    filters
}

/// Every `?N` number in `sql`, and whether it holds an anonymous `?`.
fn placeholders(sql: &str) -> (Vec<u32>, bool) {
    let (mut nums, mut anon) = (Vec::new(), false);
    for (k, _) in sql.match_indices('?') {
        let digits: String = sql[k + 1..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect();
        if digits.is_empty() {
            anon = true;
        } else {
            nums.push(digits.parse().unwrap());
        }
    }
    (nums, anon)
}

/// `(binds, first bind's argument)` of the method chain after a `sqlx::query*(…)` call that
/// ends at `call_end`: the `.bind(…)` calls before the first other method. A chain that ends
/// in a `,` (a `match` arm whose query binds the rest later) counts as `usize::MAX` binds.
fn chain_binds(src: &str, lits: &[Lit], call_end: usize) -> (usize, Option<String>) {
    let mut at = call_end;
    let (mut n, mut first) = (0, None);
    loop {
        let rest = &src[at..];
        let trimmed = rest.trim_start();
        let Some(method) = trimmed.strip_prefix('.') else {
            if trimmed.starts_with(',') && n > 0 {
                n = usize::MAX;
            }
            break;
        };
        let name: String = method
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if name != "bind" {
            break;
        }
        let open = at + (rest.len() - trimmed.len()) + 1 + name.len() + 1;
        let close = close_paren(src, lits, open);
        if n == 0 {
            first = Some(src[open..close - 1].trim().to_string());
        }
        n += 1;
        at = close;
    }
    (n, first)
}

const SCOPE_ARGS: [&str; 5] = [
    "in_scope",
    "self.db.scope()",
    "db.scope()",
    "self.1",
    "scope",
];

#[test]
fn sqlite_sql_mentions_scope_id() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut scoped: BTreeSet<String> = BTreeSet::new();
    for entry in std::fs::read_dir(root.join("migrations/sqlite")).unwrap() {
        let sql = std::fs::read_to_string(entry.unwrap().path()).unwrap();
        for (k, _) in sql.match_indices("_scope_required") {
            let name: String = sql[..k]
                .chars()
                .rev()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect();
            scoped.insert(name);
        }
    }
    assert!(
        scoped.len() >= 44,
        "scoped tables from the migrations: {scoped:?}"
    );

    let dir = root.join("src/store/sqlite");
    let mut files: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|x| x == "rs"))
        .collect();
    files.sort();
    let sources: Vec<(String, String)> = files
        .iter()
        .map(|p| {
            (
                p.file_name().unwrap().to_string_lossy().into_owned(),
                std::fs::read_to_string(p).unwrap(),
            )
        })
        .collect();
    let mut bodies = BTreeMap::new();
    for (_, src) in &sources {
        macro_bodies(src, &literals(src), &mut bodies);
    }

    let mut faults = Vec::new();
    let (mut checked, mut bound) = (0, 0);
    for (name, src) in &sources {
        let lits = literals(src);
        for stmt in statements(src, &lits) {
            let text = &stmt.text;
            if text.contains("unscoped:") {
                continue;
            }
            let line = src[..stmt.start].lines().count().max(1);
            let at = format!("{name}:{line}");
            let refs: Vec<_> = table_refs(text)
                .into_iter()
                .filter(|(_, t, _)| scoped.contains(*t))
                .collect();
            let filters = scope_filters(text);
            let reads = refs.iter().filter(|(kw, _, _)| *kw != "INTO").count();
            if !refs.is_empty() {
                checked += 1;
            }
            if filters < reads {
                let tables: Vec<_> = refs.iter().map(|(_, t, _)| *t).collect();
                faults.push(format!(
                    "{at}: {reads} scoped table reference(s) {tables:?} but {filters} \
                     `scope_id = ?1` filter(s)"
                ));
            }
            for (_, table, end) in refs.iter().filter(|(kw, _, _)| *kw == "INTO") {
                let cols = text[*end..].trim_start();
                let listed = cols
                    .strip_prefix('(')
                    .and_then(|c| c.split(')').next())
                    .is_some_and(|c| c.contains("scope_id"));
                if !listed {
                    faults.push(format!(
                        "{at}: INSERT INTO {table} without a scope_id column"
                    ));
                }
            }
            let scoped_stmt = filters > 0 || refs.iter().any(|(kw, _, _)| *kw == "INTO");
            let (_, anon) = placeholders(text);
            if scoped_stmt && anon {
                faults.push(format!(
                    "{at}: an anonymous `?` beside the scope's `?1`; number every bind"
                ));
            }

            // The call around it: binds match the placeholders, the scope goes first.
            let before = &src[..stmt.start];
            let head = before.trim_end();
            let Some(call) = head.strip_suffix('(') else {
                continue;
            };
            let Some(q) = call.rfind("sqlx::query") else {
                continue;
            };
            if call.len() - q > 60 || call[q..].contains(';') {
                continue;
            }
            if stmt.opaque {
                continue;
            }
            let Some(full) = expanded(text, &stmt.macros, &bodies) else {
                continue;
            };
            let (nums, anon) = placeholders(&full);
            if anon {
                if scoped_stmt {
                    continue; // reported above
                }
                let refs_any = table_refs(&full)
                    .iter()
                    .any(|(_, t, _)| scoped.contains(*t));
                if refs_any {
                    faults.push(format!("{at}: an anonymous `?`; number every bind"));
                }
                continue;
            }
            let rest = src[stmt.end..].trim_start();
            let rest = rest.strip_prefix(',').unwrap_or(rest).trim_start();
            if !rest.starts_with(')') {
                continue;
            }
            let call_end = src.len() - rest.len() + 1;
            let (binds, first) = chain_binds(src, &lits, call_end);
            let max = nums.iter().copied().max().unwrap_or(0) as usize;
            let distinct: BTreeSet<u32> = nums.iter().copied().collect();
            if distinct.len() != max {
                faults.push(format!(
                    "{at}: placeholders {distinct:?} skip a number up to ?{max}"
                ));
            }
            if binds != max && binds != usize::MAX {
                faults.push(format!(
                    "{at}: {binds} bind(s) for placeholders up to ?{max}"
                ));
            }
            if scope_filters(&full) > 0 || (scoped_stmt && max > 0) {
                bound += 1;
                if !first.as_deref().is_some_and(|f| SCOPE_ARGS.contains(&f)) {
                    faults.push(format!(
                        "{at}: binds {first:?} as ?1, not the scope (one of {SCOPE_ARGS:?})"
                    ));
                }
            }
        }
        // A call on a named statement (a `const`, a `let`, a closure's argument) cannot be
        // read here; every one of them is scoped, so it binds the scope first too.
        let mut from = 0;
        while let Some(n) = src[from..].find("sqlx::query") {
            let at = from + n;
            from = at + 1;
            if lits.iter().any(|l| l.start < at && at < l.end) {
                continue;
            }
            let Some(open) = src[at..].find('(').map(|k| at + k + 1) else {
                continue;
            };
            let arg = src[open..].trim_start();
            if arg.starts_with('"')
                || arg.starts_with("r\"")
                || arg.starts_with("r#")
                || arg.starts_with("concat!")
                || arg.starts_with("AssertSqlSafe")
            {
                continue;
            }
            let call_end = close_paren(src, &lits, open);
            let line = src[..at].lines().count();
            let (binds, first) = chain_binds(src, &lits, call_end);
            if binds > 0 && !first.as_deref().is_some_and(|f| SCOPE_ARGS.contains(&f)) {
                faults.push(format!(
                    "{name}:{line}: a named statement binds {first:?} first, not the scope"
                ));
            }
            bound += 1;
        }
    }
    assert!(
        checked > 300,
        "only {checked} statements found: is the lexer broken?"
    );
    assert!(
        bound > 250,
        "only {bound} scoped calls checked: is the call matcher broken?"
    );
    assert!(faults.is_empty(), "{}", faults.join("\n"));
}
