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
            if token == "*" && (first == i || tokens[i - 1] == ".") { break }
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
        let (t, b) = self.map.get(self.map.partition_point(|(_, b)| b.start < begin))?;
        if b.start >= end { return None }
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
        let n = self.map.partition_point(|(_, b)| b.start <= at);
        let Some((t, b)) = self.map[..n].last() else { return at };
        if at < b.end { t.start } else { at - b.end + t.end }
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

// MySQL checks derived table column names at prepare time. Give a bare
// parameter its name and leave explicit aliases and other columns alone.
fn inner_aliases(tokens: &[&str], markers: &[Option<&Param>]) -> BTreeMap<usize, String> {
    #[derive(Default)]
    struct List<'a> {
        first: usize,
        bare: Vec<(usize, &'a str)>,
        // MySQL compares column names case-insensitively. Keep a suffix
        // counter per name to avoid rescanning earlier duplicate aliases.
        used: BTreeMap<String, usize>,
    }
    let mut aliases = BTreeMap::new();
    let mut lists = Vec::<Option<List>>::new();
    for (i, &token) in tokens.iter().enumerate() {
        if token == "(" {
            lists.push(None);
            continue;
        }
        let Some(list) = lists.last_mut() else { continue };
        if token.eq_ignore_ascii_case("select") {
            *list = Some(List { first: i + 1, ..Default::default() });
        } else if let Some(cols) = list {
            let first = cols.first;
            if i == first && crate::is(token, &["distinct", "distinctrow", "all"]) {
                cols.first += 1;
            } else if crate::is(token, &[",", ")", "from", "where", "group", "having", "order", "limit", "union", "into"]) {
                if i == first + 1 && let Some(p) = markers[first] {
                    cols.bare.push((first, &p.name));
                } else if i > first {
                    let name = tokens[i - 1].trim_matches(['`', '\'', '"']);
                    cols.used.insert(name.to_ascii_lowercase(), 1);
                }
                if token == "," {
                    cols.first = i + 1;
                } else {
                    for &(at, name) in &cols.bare {
                        // Only lexer-validated ASCII parameter names go into SQL.
                        let key = name.to_ascii_lowercase();
                        let mut suffix = cols.used.get(&key).copied().unwrap_or(0) + 1;
                        let mut alias = name.to_owned();
                        if suffix > 1 {
                            while cols.used.contains_key(&format!("{key}_{suffix}")) { suffix += 1 }
                            alias = format!("{name}_{suffix}");
                            cols.used.insert(alias.to_ascii_lowercase(), 1);
                        }
                        cols.used.insert(key, suffix);
                        aliases.insert(at, alias);
                    }
                    *list = None;
                }
            }
        }
        if token == ")" { lists.pop(); }
    }
    aliases
}

// Preserve grammar that requires a literal, including the server's validation
// of typed dates and the case sensitivity of SHOW ... LIKE.
fn mysql_literal_only(template: &str, tokens: &[&str], i: usize) -> bool {
    if i == 0 { return false }
    let prev = tokens[i - 1];
    if crate::is(prev, &["date", "time", "timestamp", "separator"]) { return true }
    if prev == ">" {
        let end = prev.as_ptr() as usize - template.as_ptr() as usize + 1;
        return template[..end].ends_with("->") || template[..end].ends_with("->>");
    }
    i + 1 == tokens.len() && tokens[0].eq_ignore_ascii_case("show") && prev.eq_ignore_ascii_case("like")
        && !tokens[..i].iter().any(|w| w.eq_ignore_ascii_case("where"))
}

type InsertedWords = &'static [&'static str];

fn mysql_replacements(
    template: &str, tokens: &[&str], params: &[Param], values: &BTreeMap<String, String>,
    args: &mut Vec<String>, mut replace: impl FnMut(Range<usize>, &str, InsertedWords),
) -> Result<(), BindError> {
    let offset = |s: &str| s.as_ptr() as usize - template.as_ptr() as usize;
    let mut params = params.iter().peekable();
    let markers: Vec<_> = tokens.iter().map(|&token| {
        params.next_if(|p| std::ptr::eq(token, &template[p.range.clone()]))
    }).collect();
    if params.next().is_some() { return Err(BindError::Structure) }
    let aliases = inner_aliases(tokens, &markers);
    let string = |i: usize| match markers[i] {
        Some(p) => p.quoted || !number(&values[&p.name]),
        None => tokens[i].starts_with(['\'', '"']),
    };
    let mut i = 0;
    while i < tokens.len() {
        let first = i;
        i += 1;
        // In MySQL a string adjacent to another literal is concatenated.
        // Next to a function it would instead become an alias. Keep all
        // ordinary string values bound, including quotes and backslashes.
        if string(first) {
            while i < tokens.len() && string(i) { i += 1 }
        }
        if !markers[first..i].iter().any(Option::is_some) { continue }
        let literal_only = mysql_literal_only(template, tokens, first);
        let concat = i > first + 1 && !literal_only;
        if concat {
            let at = offset(tokens[first]);
            replace(at..at, "CONCAT(", &["CONCAT"]);
        }
        for j in first..i {
            if concat && j != first {
                let at = offset(tokens[j]);
                replace(at..at, ",", &[]);
            }
            let Some(p) = markers[j] else { continue };
            let value = &values[&p.name];
            if literal_only || !string(j) {
                let (sql, words) = literal(value, p.quoted, Dialect::MySql);
                replace(p.range.clone(), &sql, words);
            } else {
                // LEFT preserves a literal's width and coercibility. A bare
                // marker can become BIGINT or VARBINARY inside IFNULL or CASE.
                let width = value.chars().count().max(1);
                args.push(value.clone());
                replace(p.range.clone(), &format!("LEFT(?, {width})"), &["LEFT"]);
            }
            if let Some(alias) = aliases.get(&j) {
                replace(p.range.end..p.range.end, &format!(" AS `{alias}`"), &["AS"]);
            }
        }
        if concat {
            let at = offset(tokens[i - 1]) + tokens[i - 1].len();
            replace(at..at, ")", &[]);
        }
    }
    Ok(())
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
    let (mut text, mut map, mut inserted, mut from) = (String::new(), vec![], vec![], 0);
    let mut replace = |t: Range<usize>, sql: &str, words: InsertedWords| {
        text.push_str(&template[from..t.start]);
        let at = text.len()..text.len() + sql.len();
        text.push_str(sql);
        from = t.end;
        inserted.push((at.clone(), words));
        map.push((t, at));
    };
    if let Some(args) = &mut mysql {
        mysql_replacements(template, &tokens, params, values, args, replace)?;
    } else {
        for p in params {
            let (lit, words) = literal(&values[&p.name], p.quoted, dialect);
            replace(p.range.clone(), &lit, words);
        }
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
    // Both sequences are in source order. Consume each word once, even for
    // very large IN lists. Outside replacements the depth must also match.
    let mut original = before.iter().flatten();
    let mut actual = after.iter().flatten().peekable();
    for (range, expected) in &inserted {
        while let Some(word) = actual.next_if(|(_, w)| off(w) < range.start) {
            if original.next() != Some(word) { return Err(BindError::Structure) }
        }
        for &want in *expected {
            if actual.next_if(|(_, w)| off(w) < range.end).map(|(_, w)| *w) != Some(want) {
                return Err(BindError::Structure);
            }
        }
        if actual.peek().is_some_and(|(_, w)| off(w) < range.end) {
            return Err(BindError::Structure);
        }
    }
    if !actual.eq(original) { return Err(BindError::Structure) }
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
        assert!(!labels("SELECT db.t.*, :x FROM t").string_parameter(1));
        let arithmetic = labels("SELECT price * qty AS total, :x FROM t");
        assert_eq!(arithmetic.name(1, "LEFT(?, 3)"), "x");
        assert!(arithmetic.string_parameter(1));
    }

    #[test]
    fn mysql_concatenation_keeps_bindings_and_source_positions() {
        let sql = "SELECT 'a' /* gap */ :x :'y' 'd' AS v, :x 'tail', :n 'alias', :x AS explicit_name";
        let values = BTreeMap::from([("x".into(), "O'Brien\\".into()), ("y".into(), "42".into()), ("n".into(), "1".into())]);
        let (b, args) = bind_mysql_read(sql, &split(sql, MY).statements[0], &values).unwrap();
        assert_eq!(args, ["O'Brien\\", "42", "O'Brien\\", "O'Brien\\"]);
        assert!(!b.text.contains("Brien"));
        assert_eq!(b.text.matches("CONCAT(").count(), 2);
        assert!(b.text.contains("1 'alias'"));
        assert_eq!(b.to_template(b.text.find("AS v").unwrap()), sql.find("AS v").unwrap());
        assert_eq!(b.to_template(b.text.rfind('?').unwrap()), sql.rfind(":x").unwrap());
        assert_eq!(b.to_template(b.text.len()), sql.len());
    }

    #[test]
    fn mysql_inner_names_do_not_change_arguments_or_explicit_aliases() {
        let sql = "SELECT * FROM (SELECT DISTINCT :x, :'y', UPPER(:x) AS z, :y AS alias_name FROM t WHERE col IN (:x,:y)) r";
        let values = BTreeMap::from([("x".into(), "foo".into()), ("y".into(), "bar".into())]);
        let (b, args) = bind_mysql_read(sql, &split(sql, MY).statements[0], &values).unwrap();
        assert_eq!(args, ["foo","bar","foo","bar","foo","bar"]);
        assert_eq!(b.text, "SELECT * FROM (SELECT DISTINCT LEFT(?, 3) AS `x`, LEFT(?, 3) AS `y`, UPPER(LEFT(?, 3)) AS z, LEFT(?, 3) AS alias_name FROM t WHERE col IN (LEFT(?, 3),LEFT(?, 3))) r");
    }

    #[test]
    fn mysql_literal_slots_match_only_the_operator_and_clause() {
        let sql = "SELECT doc->:path, doc->> /* path */ :path, GROUP_CONCAT(v SEPARATOR :s), v > :s, JSON_EXTRACT(doc, :path) FROM t";
        let values = BTreeMap::from([("path".into(), "$.a".into()), ("s".into(), "'".into())]);
        let (b, args) = bind_mysql_read(sql, &split(sql, MY).statements[0], &values).unwrap();
        assert_eq!(args, ["'", "$.a"]);
        assert_eq!(b.text, "SELECT doc->'$.a', doc->> /* path */ '$.a', GROUP_CONCAT(v SEPARATOR ''''), v > LEFT(?, 1), JSON_EXTRACT(doc, LEFT(?, 3)) FROM t");
    }

    #[test]
    fn mysql_large_in_list_preserves_order_and_the_last_source_offset() {
        let sql = format!("SELECT id FROM t WHERE id IN ({}:last) ORDER BY id", ":x,".repeat(32_000));
        let values = BTreeMap::from([("x".into(), "foo".into()), ("last".into(), "bar".into())]);
        let (b, args) = bind_mysql_read(&sql, &split(&sql, MY).statements[0], &values).unwrap();
        assert_eq!(args.len(), 32_001);
        assert!(args[..32_000].iter().all(|v| v == "foo"));
        assert_eq!(args[32_000], "bar");
        assert_eq!(b.to_template(b.text.rfind('?').unwrap()), sql.find(":last").unwrap());
        assert!(b.text.ends_with(") ORDER BY id"));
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
