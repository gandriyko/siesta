//! Query parameters `:name` and `:'name'` (psql's variables: `psql -v name=…` runs the same file),
//! and their substitution as SQL literals.
//!
//! Normally values become literals that don't depend on session settings. MySQL agent reads
//! bind string expressions separately. The result is split again to prove a value added no code.

use std::collections::BTreeMap;
use std::ops::Range;

use crate::{Dialect, Severity, Statement};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Param {
    pub name: String,
    /// `:name` or `:'name'` in the source.
    pub range: Range<usize>,
    /// `:'name'`: always a string literal, also for a number.
    pub quoted: bool,
}

pub(crate) enum Found {
    Param(Param),
    /// `:"name"`, psql's identifier form: its end.
    Identifier(usize),
}

fn name_end(b: &[u8], i: usize) -> Option<usize> {
    if !b.get(i).is_some_and(|c| c.is_ascii_alphabetic() || *c == b'_') {
        return None;
    }
    Some(i + b[i..].iter().position(|c| !(c.is_ascii_alphanumeric() || *c == b'_')).unwrap_or(b.len() - i))
}

/// The parameter at the `:` at `i`, if it is one. Stricter than psql: nothing glued to what is
/// before or after it, so array slices (`a[lo:hi]`) and labels stay, and a literal put in its place
/// can't merge into a neighbouring token.
pub(crate) fn at(src: &str, i: usize) -> Option<Found> {
    let b = src.as_bytes();
    let glued = |c: u8| c.is_ascii_alphanumeric() || c >= 0x80 || matches!(c, b'_' | b'\'' | b'"' | b'`' | b'$');
    if i > 0 && (glued(b[i - 1]) || matches!(b[i - 1], b'&' | b'\\' | b')' | b']' | b':')) {
        return None;
    }
    let quote = b.get(i + 1).copied().filter(|c| matches!(c, b'\'' | b'"'));
    let start = i + 1 + usize::from(quote.is_some());
    let mut end = name_end(b, start)?;
    let name = &src[start..end];
    if let Some(q) = quote {
        if b.get(end) != Some(&q) {
            return None;
        }
        end += 1;
    }
    if b.get(end).is_some_and(|&c| glued(c)) {
        return None;
    }
    Some(if quote == Some(b'"') { Found::Identifier(end) } else { Found::Param(Param { name: name.into(), range: i..end, quoted: quote.is_some() }) })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BindError {
    /// Parameters without a value, each once, in order of appearance.
    Missing(Vec<String>),
    /// With the values in, the statement would no longer read as written.
    Structure,
}

impl std::fmt::Display for BindError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BindError::Missing(n) => write!(f, "no value for the parameter{} {}", if n.len() == 1 { "" } else { "s" }, n.join(", ")),
            BindError::Structure => f.write_str("a parameter value changes the statement's structure"),
        }
    }
}

/// One statement's text with the values in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bound {
    pub text: String,
    /// The statement as written.
    pub template: String,
    /// (placeholder in the template, literal in `text`), both relative to the statement.
    map: Vec<(Range<usize>, Range<usize>)>,
    /// The values of secret-named parameters.
    secrets: Vec<String>,
    /// Output only. Never interpolate display labels into SQL.
    pub mysql_labels: MysqlLabels,
}

/// MySQL names an unaliased expression after the text sent to the server.
/// A prepared marker loses the original parameter name.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MysqlLabels {
    columns: Vec<Option<MysqlLabel>>,
    hide_pattern: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct MysqlLabel {
    expression: String,
    original: String,
    string_parameter: bool,
}

impl MysqlLabels {
    /// Require both ordinal and exact server expression. Leave explicit aliases alone.
    pub fn name<'a>(&'a self, i: usize, server: &'a str) -> &'a str {
        if self.hide_pattern && i == 0 {
            return server.split_once(" (").map_or(server, |(name, _)| name);
        }
        match self.columns.get(i) {
            Some(Some(label)) if label.expression == server => &label.original,
            _ => server,
        }
    }

    /// True only for a projected string parameter on its own, with an optional alias.
    pub fn string_parameter(&self, i: usize) -> bool {
        matches!(self.columns.get(i), Some(Some(label)) if label.string_parameter)
    }
}

impl Bound {
    // Translate the outer SELECT list back to template ranges. Stop at a wildcard
    // because it can expand to an unknown number of result columns.
    fn select_labels(&self, tokens: &[&str]) -> MysqlLabels {
        let mut labels = MysqlLabels::default();
        if tokens.first().is_some_and(|w| w.eq_ignore_ascii_case("show")) {
            // SHOW TABLES LIKE names its result after the pattern.
            labels.hide_pattern = !self.secrets.is_empty();
            return labels;
        }
        let union = tokens.iter().any(|t| crate::is(t, &["union", "intersect", "except"]));
        let mut depth = 0u32;
        let mut start = None;
        // The final comma closes the last expression of a SELECT without FROM.
        for (i, &token) in tokens.iter().chain([&","]).enumerate() {
            match token {
                "(" => depth += 1,
                ")" => depth = depth.saturating_sub(1),
                _ => {}
            }
            if depth != 0 { continue }
            let Some(first) = start else {
                if token.eq_ignore_ascii_case("select") { start = Some(i + 1) }
                continue;
            };
            if token == "*" { break }
            if first == i && crate::is(token, &["distinct", "distinctrow", "all"]) {
                start = Some(i + 1);
                continue;
            }
            if crate::is(token, &[",", "from", "where", "group", "having", "order", "limit", "union", "into"]) {
                labels.columns.push(self.projection_label(&tokens[first..i], union));
                if token != "," { break }
                start = Some(i + 1);
            }
        }
        labels
    }

    fn projection_label(&self, projection: &[&str], union: bool) -> Option<MysqlLabel> {
        let offset = |token: &str| token.as_ptr() as usize - self.text.as_ptr() as usize;
        let begin = offset(projection.first()?);
        let last = projection.last()?;
        let end = offset(last) + last.len();
        let (t, b) = self.map.iter().find(|(_, b)| (begin..end).contains(&b.start))?;
        let original = if b.start == begin && b.end == end {
            self.template[t.clone()].trim_start_matches(':').trim_matches('\'')
        } else {
            &self.template[self.to_template(begin)..self.to_template(end)]
        };
        let tail = &projection[projection.partition_point(|w| offset(w) < b.end)..];
        let only_alias = tail.len() <= 1 || (tail.len() == 2 && tail[0].eq_ignore_ascii_case("as"));
        // A set operation can derive its result type from another SELECT.
        let string_parameter = !union && only_alias && b.start == begin && self.text[b.clone()].starts_with("LEFT(");
        Some(MysqlLabel { expression: self.text[begin..end].to_owned(), original: original.to_owned(), string_parameter })
    }

    /// `text` (a server error that may quote a value) with the secret values as `••••`.
    pub fn scrub(&self, text: &str) -> String {
        self.secrets.iter().fold(text.to_string(), |t, s| t.replace(s.as_str(), "••••"))
    }

    /// A server error's 1-based character position in `text`, as one in `template`.
    pub fn position(&self, at: usize) -> usize {
        let byte = self.text.char_indices().nth(at.saturating_sub(1)).map_or(self.text.len(), |(i, _)| i);
        self.template[..self.to_template(byte).min(self.template.len())].chars().count() + 1
    }

    /// The byte offset in the template that matches offset `at` of `text`; inside a value: its
    /// placeholder.
    pub fn to_template(&self, at: usize) -> usize {
        let mut shifted = at;
        for (t, b) in &self.map {
            if at < b.start {
                break;
            }
            if at < b.end {
                return t.start;
            }
            shifted = at - b.end + t.end;
        }
        shifted
    }
}

/// The distinct parameter names of `statements`, in order of appearance.
pub fn param_names<'a>(statements: impl IntoIterator<Item = &'a Statement>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for p in statements.into_iter().flat_map(|s| &s.params) {
        if !out.contains(&p.name) {
            out.push(p.name.clone());
        }
    }
    out
}

/// A name that says its value is a secret (Respite's rule): masked when typed, in history, and
/// not remembered.
pub fn is_secret_param(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    ["pass", "pwd", "secret", "token", "key", "credential"].iter().any(|s| lower.contains(s))
}

/// The values to keep in history: secrets as `••••`.
pub fn shown_params(params: &[Param], values: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    params.iter().filter_map(|p| values.get(&p.name).map(|v| (p.name.clone(), if is_secret_param(&p.name) { "••••".into() } else { v.clone() }))).collect()
}

/// A number written bare for `:name` (MySQL's `LIMIT :n` takes no string). Unsigned only: `-:n`
/// with `-5` would start a comment.
fn number(v: &str) -> bool {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    v.split_once('.').map_or_else(|| digits(v), |(a, b)| digits(a) && digits(b))
}

/// `value` as a literal, and the unquoted words that literal holds.
fn literal(value: &str, quoted: bool, dialect: Dialect) -> (String, &'static [&'static str]) {
    if !quoted && number(value) {
        return (value.into(), &[]);
    }
    // SQLite strings have no backslash escapes.
    if !value.contains('\\') || dialect == Dialect::Sqlite {
        return (format!("'{}'", value.replace('\'', "''")), &[]);
    }
    // With a backslash a quoted string reads differently by `standard_conforming_strings` /
    // `NO_BACKSLASH_ESCAPES`: use forms that don't.
    if dialect == Dialect::MySql {
        let hex: String = value.bytes().map(|c| format!("{c:02x}")).collect();
        return (format!("_utf8mb4 X'{hex}'"), &["_utf8mb4", "X"]);
    }
    let tag = (0..)
        .map(|n| format!("$siesta_{n}$"))
        // The first place the tag appears must be its own, after the whole value.
        .find(|t| format!("{value}{t}").find(t.as_str()) == Some(value.len()))
        .expect("some tag is not in the value");
    (format!("{tag}{value}{tag}"), &[])
}

/// Statement `st` of `src` with `values` in place of its parameters. A statement without
/// parameters comes back as written.
pub fn bind(src: &str, st: &Statement, dialect: Dialect, values: &BTreeMap<String, String>) -> Result<Bound, BindError> {
    bind_text(st.text(src), &relative_params(st), dialect, values)
}

fn relative_params(st: &Statement) -> Vec<Param> {
    st.params.iter().map(|p| Param { range: p.range.start - st.range.start..p.range.end - st.range.start, ..p.clone() }).collect()
}

/// MySQL agent reads bind string expressions. Keep validated unsigned numeric
/// literals for numeric types and LIMIT, and native syntax in literal-only positions.
pub fn bind_mysql_read(src: &str, st: &Statement, values: &BTreeMap<String, String>) -> Result<(Bound, Vec<String>), BindError> {
    let mut args = Vec::new();
    let bound = render(st.text(src), &relative_params(st), Dialect::MySql, values, Some(&mut args))?;
    Ok((bound, args))
}

/// [`bind`] for one statement's text with the ranges of its `params` relative to it.
pub fn bind_text(template: &str, params: &[Param], dialect: Dialect, values: &BTreeMap<String, String>) -> Result<Bound, BindError> {
    render(template, params, dialect, values, None)
}

fn render(template: &str, params: &[Param], dialect: Dialect, values: &BTreeMap<String, String>, mut mysql: Option<&mut Vec<String>>) -> Result<Bound, BindError> {
    if params.is_empty() {
        return Ok(Bound { text: template.into(), template: template.into(), map: vec![], secrets: vec![], mysql_labels: MysqlLabels::default() });
    }
    let mut missing: Vec<String> = vec![];
    for p in params {
        if !values.contains_key(&p.name) && !missing.contains(&p.name) {
            missing.push(p.name.clone());
        }
    }
    if !missing.is_empty() {
        return Err(BindError::Missing(missing));
    }
    let (before_file, before, tokens) = crate::lex(template, dialect, true);
    // SHOW ... LIKE requires a literal. Rewriting it as WHERE changes collation
    // and case sensitivity. A LIKE in an actual WHERE is still an expression.
    let show_like = match tokens.as_slice() {
        [show, body @ .., like, pattern] if show.eq_ignore_ascii_case("show") && like.eq_ignore_ascii_case("like")
            && !body.iter().any(|w| w.eq_ignore_ascii_case("where")) => Some(*pattern),
        _ => None,
    };
    let mut pairs = tokens.windows(2);
    let (mut text, mut map, mut inserted, mut from) = (String::new(), vec![], vec![], 0);
    for p in params {
        let t = p.range.clone();
        text.push_str(&template[from..t.start]);
        let value = &values[&p.name];
        let (lit, words) = if let Some(args) = &mut mysql && (p.quoted || !number(value)) {
            // Match the exact parameter token, ignoring comments and quoted text.
            // Native temporal literals reject invalid input. DATE(?) can return NULL.
            let token = &template[t.clone()];
            let temporal = pairs.find(|pair| std::ptr::eq(pair[1], token))
                .is_some_and(|pair| crate::is(pair[0], &["date", "time", "timestamp"]));
            if temporal || show_like.is_some_and(|pattern| std::ptr::eq(pattern, token)) {
                literal(value, true, dialect)
            } else {
                // MySQL 8 can infer BIGINT or VARBINARY for a bare marker in
                // IFNULL or CASE. LEFT gives it string type, a bounded width for
                // derived tables and the coercibility of a literal. CAST would
                // compete with the column's collation. Keep the entire string.
                let width = value.chars().count().max(1);
                args.push(value.clone());
                (format!("LEFT(?, {width})"), &["LEFT"][..])
            }
        } else {
            literal(value, p.quoted, dialect)
        };
        let at = text.len()..text.len() + lit.len();
        text.push_str(&lit);
        from = t.end;
        inserted.push((at.clone(), words));
        map.push((t, at));
    }
    text.push_str(&template[from..]);

    let mut secrets: Vec<String> = params.iter().filter(|p| is_secret_param(&p.name)).filter_map(|p| values.get(&p.name)).filter(|v| !v.is_empty()).cloned().collect();
    // Longest first: one secret may be part of another.
    secrets.sort_by_key(|s| std::cmp::Reverse(s.len()));
    let mut bound = Bound { template: template.into(), text, map, secrets, mysql_labels: MysqlLabels::default() };
    let text = &bound.text;
    let (file, after, rendered) = crate::lex(text, dialect, true);
    let [st_after] = file.statements.as_slice() else { return Err(BindError::Structure) };
    let errors = file.diagnostics.iter().any(|d| d.severity == Severity::Error);
    if errors || st_after.range != (0..text.len()) || !st_after.params.is_empty() || Some(st_after.kind) != before_file.statements.first().map(|s| s.kind) {
        return Err(BindError::Structure);
    }
    // Words are slices of `text`: their offsets come from the pointers.
    let off = |w: &str| w.as_ptr() as usize - text.as_ptr() as usize;
    let (mut outside, mut within) = (vec![], vec![vec![]; inserted.len()]);
    for &(depth, w) in after.iter().flatten() {
        match inserted.iter().position(|(r, _)| r.contains(&off(w))) {
            Some(i) => within[i].push(w),
            None => outside.push((depth, w)),
        }
    }
    let same = outside == before.concat() && within.iter().zip(&inserted).all(|(found, (_, want))| found.as_slice() == *want);
    if !same { return Err(BindError::Structure) }
    if mysql.is_some() {
        bound.mysql_labels = bound.select_labels(&rendered);
    }
    Ok(bound)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::split;
    use Dialect::{MySql as MY, Postgres as PG};

    fn found(src: &str, d: Dialect) -> Vec<(String, bool)> {
        split(src, d).statements.iter().flat_map(|s| &s.params).map(|p| (p.name.clone(), p.quoted)).collect()
    }

    #[test]
    fn mysql_temporal_literals_keep_server_validation() {
        let src = "SELECT :x, DATE /* day */ :'x', date :x, DATE(:x), 'DATE', /* DATE */ :x";
        let file = split(src, MY);
        let values = BTreeMap::from([("x".into(), "2026-12-13".into())]);
        let (bound, args) = bind_mysql_read(src, &file.statements[0], &values).unwrap();
        assert_eq!(bound.text, "SELECT LEFT(?, 10), DATE /* day */ '2026-12-13', date '2026-12-13', DATE(LEFT(?, 10)), 'DATE', /* DATE */ LEFT(?, 10)");
        assert_eq!(args, ["2026-12-13"; 3]);
        assert_eq!(bound.to_template(bound.text.find("2026").unwrap()), src.find(":'x'").unwrap());
        assert!(bind(src, &file.statements[0], MY, &values).unwrap().text.contains("date '2026-12-13'"));
    }

    #[test]
    fn mysql_strings_are_positional_data() {
        let src = "SELECT 1; SELECT :s, :'n', :s LIMIT :n";
        let st = &split(src, MY).statements[1];
        let value = "O'Brien; 🐬 \\";
        let values = BTreeMap::from([("s".into(), value.into()), ("n".into(), "3".into())]);
        let (bound, args) = bind_mysql_read(src, st, &values).unwrap();
        assert_eq!(bound.text, format!("SELECT LEFT(?, {0}), LEFT(?, 1), LEFT(?, {0}) LIMIT 3", value.chars().count()));
        assert_eq!(args, [value, "3", value]);
        assert_eq!(bound.template, st.text(src));
    }

    #[test]
    fn mysql_output_labels_follow_the_projection_and_preserve_aliases() {
        let values = BTreeMap::from([("x".into(), "one".into()), ("token".into(), "two".into())]);
        let labels = |sql: &str| bind_mysql_read(sql, &split(sql, MY).statements[0], &values).unwrap().0.mysql_labels;
        let l = labels("WITH t AS (SELECT :x) SELECT a, :x, :'token', CONCAT(:x, ',?'), :x AS label FROM t WHERE a = :x");
        assert_eq!(l.name(0, "a"), "a");
        assert_eq!(l.name(1, "LEFT(?, 3)"), "x");
        assert_eq!(l.name(2, "LEFT(?, 3)"), "token");
        assert_eq!(l.name(3, "CONCAT(LEFT(?, 3), ',?')"), "CONCAT(:x, ',?')");
        assert_eq!(l.name(4, "label"), "label");
        assert!(l.string_parameter(1) && l.string_parameter(4));
        assert!(!l.string_parameter(3));
        assert!(labels("SELECT DISTINCT :x AS v").string_parameter(0));
        assert!(!labels("SELECT :x UNION SELECT BINARY :x").string_parameter(0));
        assert!(!labels("SELECT BINARY :x").string_parameter(0));
        assert_eq!(labels("SHOW TABLES LIKE :token").name(0, "Tables_in_db (two)"), "Tables_in_db");
        assert_eq!(l.name(1, "unrelated"), "unrelated");
        assert_eq!(labels("SELECT *, :x FROM t").name(1, "LEFT(?, 3)"), "LEFT(?, 3)");
    }

    #[test]
    fn mysql_show_like_keeps_native_patterns_only_in_literal_positions() {
        let values = BTreeMap::from([("p".into(), "O'Brien%".into())]);
        let bind = |src: &str| bind_mysql_read(src, &split(src, MY).statements[0], &values).unwrap();
        for sql in [
            "SHOW TABLES LIKE :p", "show full tables from `my db` like :p",
            "SHOW SESSION VARIABLES /* info */ LIKE /* pattern */ :p", "SHOW COLUMNS FROM t LIKE :p",
        ] {
            let (b, args) = bind(sql);
            assert_eq!(b.text, sql.replace(":p", "'O''Brien%'"));
            assert!(args.is_empty());
        }
        for sql in ["SELECT name LIKE :p", "SHOW TABLES WHERE name LIKE :p", "SHOW TABLES LIKE :p + 1"] {
            let (b, args) = bind(sql);
            assert!(!b.text.contains("Brien"));
            assert_eq!(args, ["O'Brien%"]);
        }
    }

    #[test]
    fn detects_parameters() {
        let p = |n: &str| (n.to_string(), false);
        let q = |n: &str| (n.to_string(), true);
        for (sql, d, want) in [
            ("SELECT * FROM t WHERE a = :a AND b = :'b_2'", PG, vec![p("a"), q("b_2")]),
            ("SELECT :x::int, (:y), f(1,:z) LIMIT :n", PG, vec![p("x"), p("y"), p("z"), p("n")]),
            ("SELECT * FROM t WHERE a IN (:a,:b)\r\n", MY, vec![p("a"), p("b")]),
            ("SELECT a[:n] FROM t", PG, vec![p("n")]),
            ("SELECT x::int, a[1:n], a[lo:hi], a[f(x):n], a[1:2], ab:x, U&:x", PG, vec![]),
            ("SELECT ':a', \":b\", E'\\':c', $$ :d $$, $t$ :e $t$ -- :f\n/* :g */", PG, vec![]),
            ("SELECT ':a', \":b\", `:c`, @x := 1 # :d\n-- :e", MY, vec![]),
            ("SELECT :1, : a, :é, :a$x, :'a b', :a'x'", PG, vec![]),
            ("DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT :a; END //", MY, vec![]),
        ] {
            assert_eq!(found(sql, d), want, "{sql}");
        }
        let f = split("SELECT * FROM :\"t\"", PG);
        assert!(f.statements[0].params.is_empty() && f.diagnostics.iter().any(|d| d.severity == Severity::Error && d.message.contains(":\"t\"")), "{f:?}");
        // A parameter name is not a word of the statement.
        assert_eq!(split("SELECT :into", PG).statements[0].kind, crate::Kind::Query);
    }

    fn bound(sql: &str, d: Dialect, values: &[(&str, &str)]) -> Result<String, BindError> {
        let values = values.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        bind(sql, &split(sql, d).statements[0], d, &values).map(|b| b.text)
    }

    #[test]
    fn binds_literals() {
        assert_eq!(bound("SELECT :a, :'a', :b", PG, &[("a", "5"), ("b", "x")]).unwrap(), "SELECT 5, '5', 'x'");
        assert_eq!(bound("SELECT :a, :b, :c, :d", PG, &[("a", "-5"), ("b", "1.5"), ("c", "1."), ("d", "")]).unwrap(), "SELECT '-5', 1.5, '1.', ''");
        assert_eq!(bound("SELECT :a, :b", PG, &[("b", "1")]), Err(BindError::Missing(vec!["a".into()])));
        assert_eq!(bound("SELECT 1", PG, &[]).unwrap(), "SELECT 1");
        assert_eq!(bound("SELECT :a", PG, &[("a", "it's")]).unwrap(), "SELECT 'it''s'");
        assert_eq!(bound("SELECT :a", PG, &[("a", r"a\b")]).unwrap(), r"SELECT $siesta_0$a\b$siesta_0$");
        assert_eq!(bound("SELECT :a", PG, &[("a", r"\$siesta_0$")]).unwrap(), r"SELECT $siesta_1$\$siesta_0$$siesta_1$");
        assert_eq!(bound("SELECT :a", PG, &[("a", r"\$siesta_0")]).unwrap(), r"SELECT $siesta_1$\$siesta_0$siesta_1$");
        assert_eq!(bound("SELECT :a", MY, &[("a", r"a\'")]).unwrap(), "SELECT _utf8mb4 X'615c27'");
    }

    #[test]
    fn hostile_values_stay_one_literal() {
        let values = ["'; DROP TABLE t; --", "\\'; DROP TABLE t; --", "$$; DELETE FROM t", "*/ x /*", "a\n-- b\r;", "с\\", "\"`", "$siesta_0$ x \\"];
        for d in [PG, MY] {
            for v in values {
                for sql in ["SELECT * FROM t WHERE a = :a AND b = 1", "DELETE FROM t WHERE a = :'a'"] {
                    let text = bound(sql, d, &[("a", v)]).unwrap_or_else(|e| panic!("{v:?} {d:?}: {e}"));
                    let file = split(&text, d);
                    assert_eq!(file.statements.len(), 1, "{text}");
                    assert!(!crate::is_destructive(&text, d), "{text}");
                }
            }
        }
    }

    #[test]
    fn maps_positions_back() {
        let sql = "SELECT :a, nope, :b";
        let values = [("a".to_string(), "long value".to_string()), ("b".to_string(), "1".to_string())].into();
        let b = bind(sql, &split(sql, PG).statements[0], PG, &values).unwrap();
        assert_eq!(b.text, "SELECT 'long value', nope, 1");
        assert_eq!(b.to_template(0), 0);
        assert_eq!(b.to_template(10), 7);
        assert_eq!(b.to_template(b.text.find("nope").unwrap()), sql.find("nope").unwrap());
        assert_eq!(b.to_template(b.text.len()), sql.len());
        assert_eq!(b.position(b.text.find("nope").unwrap() + 1), sql.find("nope").unwrap() + 1);
    }

    #[test]
    fn an_error_text_loses_secret_values() {
        let src = "SELECT :api_token, :name";
        let st = &crate::split(src, Dialect::Postgres).statements[0];
        let values = BTreeMap::from([("api_token".to_string(), "hunter2".to_string()), ("name".to_string(), "bob".to_string())]);
        let bound = bind(src, st, Dialect::Postgres, &values).unwrap();
        assert_eq!(bound.scrub("invalid input: \"hunter2\" near bob"), "invalid input: \"••••\" near bob");
    }
}
