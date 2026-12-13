//! Splits a query file into statements with positions: `.sql` (Postgres / MySQL / SQLite dialects),
//! Elasticsearch `.es` files (requests, see [`es`]) and MongoDB `.mongodb.js` files (mongosh
//! calls, see [`mongo`]).
//!
//! Splitting never fails: problems go to `diagnostics`. Offsets are byte offsets into the
//! source, lines are 1-based.

use std::borrow::Cow;
use std::ops::Range;

mod es;
mod mongo;
mod params;
pub use es::{Request as EsRequest, kind as es_kind, normalize_path as es_normalize_path, request as es_request};
pub use mongo::{COLLECTION_METHODS as MONGO_COLLECTION_METHODS, Call as MongoCall, DB_METHODS as MONGO_DB_METHODS, FIND_CHAIN as MONGO_FIND_CHAIN, SHOW as MONGO_SHOW, kind as mongo_kind, parse as mongo_parse};
pub use params::{BindError, Bound, Param, bind, bind_mysql_read, bind_text, is_secret_param, param_names, shown_params};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Dialect {
    #[default]
    Postgres,
    /// MySQL and MariaDB.
    MySql,
    /// Elasticsearch requests in Kibana console format (`.es` files).
    Elastic,
    /// MongoDB calls in mongosh syntax (`.mongodb.js` files).
    Mongo,
    /// SQLite database files.
    Sqlite,
}

impl Dialect {
    /// What starts a directive comment: `--` in SQL, `#` in `.es` files, `//` in `.mongodb.js`.
    pub fn comment(self) -> &'static str {
        match self {
            Dialect::Elastic => "#",
            Dialect::Mongo => "//",
            Dialect::Postgres | Dialect::MySql | Dialect::Sqlite => "--",
        }
    }

    /// Postgres, MySQL or SQLite: statements are SQL.
    pub fn is_sql(self) -> bool {
        matches!(self, Dialect::Postgres | Dialect::MySql | Dialect::Sqlite)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// SELECT-like: can be wrapped in `SELECT * FROM (…) AS q` for paging, sorting and filters.
    Query,
    /// Returns rows but can't be wrapped: SHOW, EXPLAIN, DESCRIBE.
    Read,
    Other,
}

impl Kind {
    /// Whether a statement of this kind asks for confirmation on a `protected` connection: everything
    /// that is not a plain read (`Other`: DML, DDL, `SELECT … INTO`, `FOR UPDATE`, SET, BEGIN, CALL…).
    pub fn needs_protected_confirm(self) -> bool {
        self == Kind::Other
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Statement {
    /// Text sent to the server: first token up to the delimiter, without leading or trailing
    /// comments and whitespace.
    pub range: Range<usize>,
    pub line: usize,
    /// `-- @name`
    pub name: Option<String>,
    /// `-- @page-size`
    pub page_size: Option<usize>,
    /// `-- @confirm`
    pub confirm: bool,
    pub kind: Kind,
    /// `:name` / `:'name'` in the statement (SQL only), see [`bind`].
    pub params: Vec<Param>,
}

impl Statement {
    pub fn text<'a>(&self, src: &'a str) -> &'a str {
        &src[self.range.clone()]
    }

    /// `@name`, or the first line of the statement.
    pub fn label<'a>(&'a self, src: &'a str) -> &'a str {
        self.name.as_deref().unwrap_or_else(|| self.text(src).lines().next().unwrap_or("").trim_end())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub range: Range<usize>,
    pub severity: Severity,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SqlFile {
    /// `-- @connection` before the first statement.
    pub connection: Option<String>,
    /// Where that directive's comment sits in the source.
    pub connection_at: Option<Range<usize>>,
    /// `-- @database` before the first statement, and where it sits.
    pub database: Option<String>,
    pub database_at: Option<Range<usize>>,
    pub statements: Vec<Statement>,
    pub diagnostics: Vec<Diagnostic>,
}

impl SqlFile {
    /// The statement the cursor belongs to: a cursor between statements (blank line, comment)
    /// belongs to the previous one, a cursor before the first one to the first.
    pub fn statement_at(&self, offset: usize) -> Option<&Statement> {
        let i = self.statements.partition_point(|s| s.range.start <= offset);
        self.statements.get(i.saturating_sub(1))
    }
}

pub const DIRECTIVES: &[&str] = &["connection", "database", "name", "page-size", "confirm"];

/// `src` with the value of its `-- @connection` directive replaced by `name`, or the whole
/// directive line removed for `None`. `None` back when the file has no directive.
pub fn rewrite_connection(src: &str, dialect: Dialect, name: Option<&str>) -> Option<String> {
    let at = split(src, dialect).connection_at?;
    rewrite_directive_at(src, at, "connection", name)
}

/// Same as [`rewrite_connection`] for the `-- @database` directive.
pub fn rewrite_database(src: &str, dialect: Dialect, name: Option<&str>) -> Option<String> {
    let at = split(src, dialect).database_at?;
    rewrite_directive_at(src, at, "database", name)
}

/// `src` running on connection `name` (`None`: none), as Respite's `# @env` line: the
/// `-- @connection` directive is replaced, inserted as the first line, or removed. A
/// `-- @database` line goes too when the connection changes (a database belongs to its server).
pub fn set_connection(src: &str, dialect: Dialect, name: Option<&str>) -> String {
    let file = split(src, dialect);
    if file.connection.as_deref() == name {
        return src.to_string();
    }
    let src = rewrite_database(src, dialect, None).unwrap_or_else(|| src.to_string());
    match (rewrite_connection(&src, dialect, name), name) {
        (Some(s), _) => s,
        (None, Some(n)) => format!("{} @connection {n}\n{src}", dialect.comment()),
        (None, None) => src,
    }
}

/// `src` running on database `name` (`None`: the connection's default): the `-- @database`
/// directive is replaced, removed, or inserted right after `-- @connection` (else first).
pub fn set_database(src: &str, dialect: Dialect, name: Option<&str>) -> String {
    let file = split(src, dialect);
    if file.database.as_deref() == name {
        return src.to_string();
    }
    match (rewrite_database(src, dialect, name), name) {
        (Some(s), _) => s,
        (None, Some(n)) => {
            // After the line holding `-- @connection`, so the two read together.
            let at = file.connection_at.map_or(0, |r| src[r.end..].find('\n').map_or(src.len(), |i| r.end + i + 1));
            let nl = if at == src.len() && !src.is_empty() && !src.ends_with('\n') { "\n" } else { "" };
            format!("{}{nl}{} @database {n}\n{}", &src[..at], dialect.comment(), &src[at..])
        }
        (None, None) => src.to_string(),
    }
}

fn rewrite_directive_at(src: &str, at: Range<usize>, word: &str, name: Option<&str>) -> Option<String> {
    let text = &src[at.clone()];
    let end = at.start + text.trim_end().len();
    if let Some(n) = name {
        let w = text.find(&format!("@{word}"))? + word.len() + 1;
        let from = at.start + w + (text[w..].len() - text[w..].trim_start().len());
        return Some(format!("{}{n}{}", &src[..from], &src[end..]));
    }
    // Removal takes the whole line (its newline too) unless something else shares it.
    let line_start = src[..at.start].rfind('\n').map_or(0, |i| i + 1);
    let alone = src[line_start..at.start].trim().is_empty();
    let (from, mut to) = if alone { (line_start, end) } else { (at.start, end) };
    if alone {
        match src[to..].find('\n') {
            Some(l) if src[to..to + l].trim().is_empty() => to += l + 1,
            None if src[to..].trim().is_empty() => to = src.len(),
            _ => {}
        }
    }
    Some(format!("{}{}", &src[..from], &src[to..]))
}

pub fn split(src: &str, dialect: Dialect) -> SqlFile {
    match dialect {
        Dialect::Elastic => return es::split(src),
        Dialect::Mongo => return mongo::split(src),
        Dialect::Postgres | Dialect::MySql | Dialect::Sqlite => {}
    }
    split_words(src, dialect, false).0
}

type Words<'a> = Vec<(u32, &'a str)>;

/// `split`, plus (with `keep`) the unquoted words with their parenthesis depth of every statement.
fn split_words(src: &str, dialect: Dialect, keep: bool) -> (SqlFile, Vec<Words<'_>>) {
    let (file, words, _) = lex(src, dialect, keep);
    (file, words)
}

/// [`split_words`], plus (with `keep`) every token of the source: no comments, no whitespace.
fn lex(src: &str, dialect: Dialect, keep: bool) -> (SqlFile, Vec<Words<'_>>, Vec<&str>) {
    Splitter {
        src,
        b: src.as_bytes(),
        pg: dialect == Dialect::Postgres,
        lite: dialect == Dialect::Sqlite,
        block: 0,
        out: SqlFile::default(),
        delim: ";".into(),
        start: None,
        last: 0,
        words: Vec::new(),
        depth: 0,
        pending: Pending::default(),
        lines: (0, 1),
        keep,
        kept: Vec::new(),
        tokens: Vec::new(),
        params: Vec::new(),
    }
    .run()
}

#[derive(Default)]
struct Pending {
    name: Option<String>,
    page_size: Option<usize>,
    confirm: bool,
}

struct Splitter<'a> {
    src: &'a str,
    b: &'a [u8],
    pg: bool,
    /// SQLite: `[name]` identifiers, no backslash escapes, no `#` comments, trigger bodies.
    lite: bool,
    /// SQLite `CREATE TRIGGER … BEGIN … END`: open `BEGIN` / `CASE` blocks; a `;` inside one is
    /// part of the trigger.
    block: u32,
    out: SqlFile,
    delim: String,
    /// First token of the current statement.
    start: Option<usize>,
    /// End of the current statement's last token.
    last: usize,
    /// Unquoted words of the current statement with their parenthesis depth, for `classify`.
    words: Vec<(u32, &'a str)>,
    depth: u32,
    /// Directives seen since the previous statement.
    pending: Pending,
    /// (offset, line) of the last line lookup: lines are counted incrementally.
    lines: (usize, usize),
    keep: bool,
    kept: Vec<Words<'a>>,
    /// With `keep`: every token, see [`lex`].
    tokens: Vec<&'a str>,
    /// Parameters of the current statement.
    params: Vec<Param>,
}

impl<'a> Splitter<'a> {
    fn run(mut self) -> (SqlFile, Vec<Words<'a>>, Vec<&'a str>) {
        let b = self.b;
        let (mut i, mut line_start) = (0, true);
        while i < b.len() {
            let c = b[i];
            if c.is_ascii_whitespace() {
                line_start |= c == b'\n';
                i += 1;
                continue;
            }
            let at_line_start = std::mem::replace(&mut line_start, false);
            if b[i..].starts_with(self.delim.as_bytes()) {
                if self.block > 0 {
                    self.touch(i);
                    i += 1;
                    self.last = i;
                    continue;
                }
                self.finish();
                i += self.delim.len();
                continue;
            }
            if c == b'-'
                && b.get(i + 1) == Some(&b'-')
                // MySQL: `--` starts a comment only before whitespace or a control char.
                && (self.pg || self.lite || b.get(i + 2).is_none_or(|c| c.is_ascii_whitespace() || c.is_ascii_control()))
            {
                // Postgres ends it at `\r` too: past it the server runs code this lexer would skip.
                let end = if self.pg { b[i..].iter().position(|&c| c == b'\n' || c == b'\r').map_or(b.len(), |p| i + p) } else { line_end(b, i) };
                self.directive(i..end);
                i = end;
                continue;
            }
            if c == b'#' && !self.pg && !self.lite {
                i = line_end(b, i);
                continue;
            }
            if c == b'/' && b.get(i + 1) == Some(&b'*') {
                i = self.block_comment(i);
                continue;
            }
            if at_line_start && !self.pg && !self.lite && is_word_start(c) {
                let end = word_end(b, i);
                if self.src[i..end].eq_ignore_ascii_case("delimiter") {
                    i = self.delimiter_command(i, end);
                    continue;
                }
            }
            self.touch(i);
            let from = i;
            i = match c {
                b'\'' => self.quoted(i, b'\'', !self.pg && !self.lite),
                b'"' => self.quoted(i, b'"', !self.pg && !self.lite),
                b'`' if !self.pg => self.quoted(i, b'`', false),
                b'[' if self.lite => self.bracketed(i),
                b'$' if self.pg => self.dollar(i),
                b':' if b.get(i + 1) == Some(&b':') => i + 2,
                // Not under a `DELIMITER`: a routine body keeps its colons.
                b':' if self.delim == ";" => match params::at(self.src, i) {
                    Some(params::Found::Param(p)) => {
                        let end = p.range.end;
                        self.params.push(p);
                        end
                    }
                    Some(params::Found::Identifier(end)) => {
                        let m = format!("{}: identifiers can't be parameters", &self.src[i..end]);
                        self.diag(i..end, Severity::Error, m);
                        end
                    }
                    None => i + 1,
                },
                // SQLite `PRAGMA name = value` sets: the classifier must see the `=`.
                b'=' if self.words.first().is_some_and(|(_, w)| w.eq_ignore_ascii_case("pragma")) => {
                    self.words.push((self.depth, &self.src[i..i + 1]));
                    i + 1
                }
                b'(' => {
                    self.depth += 1;
                    i + 1
                }
                b')' => {
                    self.depth = self.depth.saturating_sub(1);
                    i + 1
                }
                _ if is_word_start(c) => {
                    let end = word_end(b, i);
                    let word = &self.src[i..end];
                    self.words.push((self.depth, word));
                    if self.lite {
                        self.trigger_block(word);
                    }
                    if self.pg && word.eq_ignore_ascii_case("e") && b.get(end) == Some(&b'\'') {
                        self.quoted(end, b'\'', true) // E'…' with backslash escapes
                    } else {
                        end
                    }
                }
                _ => i + 1,
            };
            self.last = i;
            if self.keep {
                self.tokens.push(self.src.get(from..i).unwrap_or_default());
            }
        }
        self.finish();
        (self.out, self.kept, self.tokens)
    }

    /// A statement token at `i`: starts a statement if none is open.
    fn touch(&mut self, i: usize) {
        if self.start.is_none() {
            self.start = Some(i);
            let (off, line) = self.lines;
            self.lines = (i, line + self.b[off..i].iter().filter(|&&c| c == b'\n').count());
        }
    }

    fn finish(&mut self) {
        let pending = std::mem::take(&mut self.pending);
        if let Some(start) = self.start.take() {
            self.out.statements.push(Statement {
                range: start..self.last,
                line: self.lines.1,
                name: pending.name,
                page_size: pending.page_size,
                confirm: pending.confirm,
                kind: classify(&self.words),
                params: std::mem::take(&mut self.params),
            });
            if let (Some(reason @ ("UPDATE without WHERE" | "DELETE without WHERE")), Some(&(_, first))) = (reason(&self.words), self.words.first()) {
                let what = if reason.starts_with("UPDATE") { "changes" } else { "deletes" };
                self.diag(start..start + first.len(), Severity::Warning, format!("{reason}: every row {what}"));
            }
        }
        if self.keep {
            self.kept.push(std::mem::take(&mut self.words));
        }
        self.words.clear();
        self.depth = 0;
        self.block = 0;
    }

    /// SQLite: follows the `BEGIN … END` body of a `CREATE [TEMP] TRIGGER` (and the `CASE … END`
    /// inside it) after `word` was read, so its `;` don't end the statement.
    fn trigger_block(&mut self, word: &str) {
        let w: Vec<&str> = self.words.iter().take(3).map(|(_, w)| *w).collect();
        let trigger = w.len() >= 2 && is(w[0], &["create"]) && (is(w[1], &["trigger"]) || (is(w[1], &["temp", "temporary"]) && w.get(2).is_some_and(|t| is(t, &["trigger"]))));
        if !trigger {
            return;
        }
        if is(word, &["begin"]) || (self.block > 0 && is(word, &["case"])) {
            self.block += 1;
        } else if self.block > 0 && is(word, &["end"]) {
            self.block -= 1;
        }
    }

    /// SQLite `[name]`: no escapes, ends at the first `]`.
    fn bracketed(&mut self, i: usize) -> usize {
        match self.b[i + 1..].iter().position(|&c| c == b']') {
            Some(p) => i + 2 + p,
            None => {
                self.diag(i..self.b.len(), Severity::Error, "Unclosed [");
                self.b.len()
            }
        }
    }

    fn diag(&mut self, range: Range<usize>, severity: Severity, message: impl Into<String>) {
        self.out.diagnostics.push(Diagnostic { range, severity, message: message.into() });
    }

    /// Returns the offset after the closing quote. A doubled quote is an escaped quote.
    fn quoted(&mut self, i: usize, quote: u8, backslash: bool) -> usize {
        let mut j = i + 1;
        while let Some(&c) = self.b.get(j) {
            if (backslash && c == b'\\') || (c == quote && self.b.get(j + 1) == Some(&quote)) {
                j += 2;
            } else if c == quote {
                return j + 1;
            } else {
                j += 1;
            }
        }
        self.diag(i..self.b.len(), Severity::Error, format!("Unclosed {}", quote as char));
        self.b.len()
    }

    fn block_comment(&mut self, i: usize) -> usize {
        let (b, mut j, mut depth) = (self.b, i + 2, 1);
        while j < b.len() {
            if self.pg && b[j..].starts_with(b"/*") {
                depth += 1; // Postgres comments nest
                j += 2;
            } else if b[j..].starts_with(b"*/") {
                depth -= 1;
                j += 2;
                if depth == 0 {
                    return j;
                }
            } else {
                j += 1;
            }
        }
        self.diag(i..b.len(), Severity::Error, "Unclosed /* comment");
        b.len()
    }

    /// `$$ … $$` / `$tag$ … $tag$`; a lone `$` or `$1` is just a token.
    fn dollar(&mut self, i: usize) -> usize {
        let b = self.b;
        let mut j = i + 1;
        // Postgres tags take non-ASCII letters too (`$é$`): read as a lone `$`, the string's text
        // would look like code here (a `WHERE` that is only text on the server).
        if b.get(j).is_some_and(|&c| c.is_ascii_alphabetic() || c == b'_' || c >= 0x80) {
            while b.get(j).is_some_and(|&c| c.is_ascii_alphanumeric() || c == b'_' || c >= 0x80) {
                j += 1;
            }
        }
        if b.get(j) != Some(&b'$') {
            return i + 1;
        }
        let tag = &self.src[i..=j];
        match self.src[j + 1..].find(tag) {
            Some(pos) => j + 1 + pos + tag.len(),
            None => {
                self.diag(i..b.len(), Severity::Error, format!("Unclosed {tag}"));
                b.len()
            }
        }
    }

    /// MySQL client command `DELIMITER x`: ends the open statement, never reaches the server.
    fn delimiter_command(&mut self, i: usize, word_end: usize) -> usize {
        self.finish();
        let end = line_end(self.b, i);
        match self.src[word_end..end].split_whitespace().next() {
            Some(d) => self.delim = d.into(),
            None => self.diag(i..end, Severity::Error, "DELIMITER needs a value"),
        }
        end
    }

    /// `-- @word value` between statements; other comments are plain comments.
    fn directive(&mut self, comment: Range<usize>) {
        if self.start.is_some() {
            return;
        }
        let Some(rest) = self.src[comment.start + 2..comment.end].trim().strip_prefix('@') else {
            return;
        };
        let top = self.out.statements.is_empty();
        directive_word(&mut self.out, &mut self.pending, rest, comment, top);
    }
}

/// A directive `rest` (after `@`) in the comment at `comment`; `top`: no statement before it.
fn directive_word(out: &mut SqlFile, pending: &mut Pending, rest: &str, comment: Range<usize>, top: bool) {
    let (word, value) = rest.split_once(char::is_whitespace).map_or((rest, ""), |(w, v)| (w, v.trim()));
    let mut warn = |msg: String| out.diagnostics.push(Diagnostic { range: comment.clone(), severity: Severity::Warning, message: msg });
    match (word, value) {
        ("connection" | "database" | "name", "") => warn(format!("`@{word}` needs a value")),
        ("database", _) if top => {
            out.database = Some(value.into());
            out.database_at = Some(comment);
        }
        ("database", _) => warn("`@database` applies only at the top of the file".into()),
        ("connection", _) if top => {
            out.connection = Some(value.into());
            out.connection_at = Some(comment);
        }
        ("connection", _) => warn("`@connection` applies only at the top of the file".into()),
        ("name", _) => pending.name = Some(value.into()),
        ("page-size", _) => match value.parse() {
            Ok(n) if n > 0 => pending.page_size = Some(n),
            _ => warn("`@page-size` needs a positive number".into()),
        },
        ("confirm", _) => pending.confirm = true,
        _ => warn(format!("Unknown directive `@{word}`")),
    }
}

fn is(w: &str, list: &[&str]) -> bool {
    list.iter().any(|k| w.eq_ignore_ascii_case(k))
}

/// The statement an `EXPLAIN [ANALYZE | (options)] …` or MariaDB `ANALYZE …` wraps, and whether
/// it actually runs (`ANALYZE`). `EXPLAIN` without it only plans.
fn explain_inner<'w, 'a>(words: &'w [(u32, &'a str)]) -> Option<(&'w [(u32, &'a str)], bool)> {
    let first = words.first()?.1;
    let analyze_first = is(first, &["analyze", "analyse"]);
    if !analyze_first && !is(first, &["explain"]) {
        return None;
    }
    let options = ["analyze", "analyse", "verbose", "extended", "partitions", "format", "json", "tree", "traditional", "query", "plan"];
    let at = 1 + words[1..].iter().position(|(d, w)| *d == 0 && !is(w, &options))?;
    let runs = analyze_first || words[1..at].iter().any(|(_, w)| is(w, &["analyze", "analyse"]));
    Some((&words[at..], runs))
}

fn classify(words: &[(u32, &str)]) -> Kind {
    let Some(&(_, first)) = words.first() else { return Kind::Other };
    if is(first, &["explain"]) {
        // `EXPLAIN ANALYZE <DML>` executes the DML: never "just a read".
        return match explain_inner(words) {
            Some((inner, true)) if classify(inner) != Kind::Query => Kind::Other,
            // All of it in parentheses (`EXPLAIN ANALYZE (WITH … DELETE …)`): no inner statement found.
            None if words.iter().any(|(_, w)| is(w, &["analyze", "analyse"])) && writes_or_locks(words) => Kind::Other,
            _ => Kind::Read,
        };
    }
    if is(first, &["show", "describe", "desc"]) {
        return Kind::Read;
    }
    if is(first, &["pragma"]) {
        return pragma_kind(words);
    }
    if is(first, &["with"]) {
        // ponytail: a column named `delete` / `update` in a CTE makes it Other (just not wrapped).
        // Postgres can't nest a data-modifying WITH in a subquery, so any DML word disqualifies.
        if words.iter().any(|(_, w)| is(w, &["insert", "update", "delete", "merge"])) {
            return Kind::Other;
        }
    } else if !is(first, &["select", "table", "values"]) {
        return Kind::Other;
    }
    if into_or_locks(words) { Kind::Other } else { Kind::Query }
}

/// `INTO` or `FOR UPDATE | SHARE | NO KEY UPDATE | KEY SHARE`, at any parenthesis depth: MySQL runs
/// `(SELECT … INTO OUTFILE '…')`, and a subquery's `FOR UPDATE` takes its locks.
// ponytail: `substring(a FOR share)` with a column of that name is a false refusal, never a miss.
fn into_or_locks(words: &[(u32, &str)]) -> bool {
    let at = |i: usize, list: &[&str]| words.get(i).is_some_and(|(_, w)| is(w, list));
    (0..words.len()).any(|i| {
        at(i, &["into"])
            || (at(i, &["for"])
                && (at(i + 1, &["update", "share"]) || (at(i + 1, &["no"]) && at(i + 2, &["key"])) || (at(i + 1, &["key"]) && at(i + 2, &["share"]))))
    })
}

fn writes_or_locks(words: &[(u32, &str)]) -> bool {
    into_or_locks(words) || words.iter().any(|(_, w)| is(w, &["insert", "update", "delete", "merge"]))
}

/// SQLite pragmas that only report something, also with an argument (`table_info(t)`).
const PRAGMA_READS: &[&str] = &[
    "table_info", "table_xinfo", "table_list", "index_list", "index_info", "index_xinfo", "foreign_key_list", "foreign_key_check", "integrity_check",
    "quick_check", "database_list", "collation_list", "function_list", "module_list", "pragma_list", "compile_options", "data_version", "freelist_count",
    "page_count", "schema_version", "user_version", "application_id", "encoding", "journal_mode", "foreign_keys", "page_size", "cache_size", "busy_timeout",
    "synchronous", "auto_vacuum", "query_only", "recursive_triggers", "temp_store", "locking_mode", "max_page_count", "secure_delete", "legacy_alter_table",
];

/// SQLite `PRAGMA`: a read when it only reports (`PRAGMA user_version`, `PRAGMA table_info(t)`);
/// setting a value (`= …`) or a pragma that acts (`optimize`, `wal_checkpoint`…) is `Other`.
fn pragma_kind(words: &[(u32, &str)]) -> Kind {
    // `PRAGMA [schema.]name`: the word lexer drops the dot.
    let name = match words {
        [_, (_, s), (_, n), ..] if PRAGMA_READS.iter().any(|p| n.eq_ignore_ascii_case(p)) && !PRAGMA_READS.iter().any(|p| s.eq_ignore_ascii_case(p)) => *n,
        [_, (_, n), ..] => *n,
        _ => return Kind::Other,
    };
    let reads = PRAGMA_READS.iter().any(|p| name.eq_ignore_ascii_case(p));
    if words.iter().any(|(_, w)| *w == "=") {
        return Kind::Other;
    }
    // A value in parentheses is an argument for the reads that take one, and a setting for the
    // others (`journal_mode(WAL)` sets).
    let has_arg = words.iter().any(|(d, _)| *d > 0);
    let with_arg = ["table_info", "table_xinfo", "table_list", "index_list", "index_info", "index_xinfo", "foreign_key_list", "foreign_key_check", "integrity_check", "quick_check"];
    if reads && (!has_arg || with_arg.iter().any(|p| name.eq_ignore_ascii_case(p))) { Kind::Read } else { Kind::Other }
}

/// The statement (text as returned by `Statement::text`) needs a confirmation on a protected connection:
/// `DROP`, `TRUNCATE`, `ALTER`, and `UPDATE` / `DELETE` without a top-level `WHERE`.
/// A token check, not a parser: comments, strings and quoted names are skipped, and a `WHERE`
/// inside a subquery does not count.
// ponytail: `WITH … DELETE` is looked up by its first top-level UPDATE / DELETE; a parser would be exact.
pub fn is_destructive(text: &str, dialect: Dialect) -> bool {
    destructive_reason(text, dialect).is_some()
}

/// Why [`is_destructive`] says yes (`"DROP"`, `"UPDATE without WHERE"`, …).
pub fn destructive_reason(text: &str, dialect: Dialect) -> Option<&'static str> {
    if dialect == Dialect::Elastic {
        return es::requests(text).iter().find_map(es::reason);
    }
    if dialect == Dialect::Mongo {
        return mongo::split(text).statements.iter().filter_map(|s| mongo::parse(s.text(text)).ok()).find_map(|c| mongo::reason(&c));
    }
    // The splitter's own lexer (strings, comments, dollar quotes), so both agree on what is a word.
    split_words(text, dialect, true).1.iter().find_map(|w| reason(w))
}

/// Whether any statement of `text` changes the schema (`CREATE`, `ALTER`, `DROP`, `RENAME`,
/// `TRUNCATE`, `COMMENT ON`), so a cached schema is stale after it ran. Same top-level-token
/// approach as [`is_destructive`]; `EXPLAIN` without `ANALYZE` does not run its statement.
pub fn is_schema_changing(text: &str, dialect: Dialect) -> bool {
    if dialect == Dialect::Elastic {
        return es::requests(text).iter().any(es::schema_changing);
    }
    if dialect == Dialect::Mongo {
        return mongo::split(text).statements.iter().filter_map(|s| mongo::parse(s.text(text)).ok()).any(|c| mongo::schema_changing(&c));
    }
    fn changes(words: &[(u32, &str)]) -> bool {
        let Some(&(_, first)) = words.first() else { return false };
        if let Some((inner, runs)) = explain_inner(words) {
            return runs && changes(inner);
        }
        is(first, &["create", "alter", "drop", "rename", "truncate"]) || (is(first, &["comment"]) && words.get(1).is_some_and(|&(_, w)| is(w, &["on"])))
    }
    split_words(text, dialect, true).1.iter().any(|w| changes(w))
}

/// The first statement of `text` is `EXPLAIN …` (SQL dialects only). Postgres `ANALYZE t` and
/// MariaDB `ANALYZE SELECT …` are not. Comments and strings are skipped like in the splitter.
pub fn is_explain(text: &str, dialect: Dialect) -> bool {
    dialect.is_sql() && split_words(text, dialect, true).1.first().and_then(|w| w.first()).is_some_and(|&(_, w)| is(w, &["explain"]))
}

/// What one statement is whatever its comments, spacing, letter case, quoted names and values:
/// SQL literals, numbers and parameters all read as `?` (`id = :id` and `ID=5` are the same).
/// Elasticsearch requests and MongoDB calls keep their values.
pub fn fingerprint(text: &str, dialect: Dialect) -> String {
    match dialect {
        Dialect::Elastic => {
            let squeeze = |s: &str| s.split_whitespace().collect::<String>();
            return es::request(text).map_or_else(|| squeeze(text), |r| format!("{} {} {}", r.method, r.path, squeeze(&r.body)));
        }
        Dialect::Mongo => return mongo::parse(text).map_or_else(|_| text.to_string(), |c| format!("{c:?}")),
        Dialect::Postgres | Dialect::MySql | Dialect::Sqlite => {}
    }
    let mut out: Vec<String> = Vec::new();
    for t in lex(text, dialect, true).2 {
        let b = t.as_bytes();
        let value = match b {
            [b'\'' | b'0'..=b'9', ..] | [b'e' | b'E', b'\'', ..] => true,
            [b'"', ..] => dialect == Dialect::MySql,
            [b'$', _, ..] => true,
            [b':', n, ..] => *n != b':',
            _ => false,
        };
        if !value {
            out.push(t.trim_matches(['"', '`']).to_lowercase());
        } else if out.last().is_none_or(|l| l != "?") {
            // The digits of a number come one by one.
            out.push("?".into());
        }
    }
    out.join(" ")
}

/// SQLite: some statement of `text` is `ATTACH` or `VACUUM … INTO`.
pub fn opens_other_file(text: &str) -> bool {
    split_words(text, Dialect::Sqlite, true).1.iter().any(|w| match w.first() {
        Some((_, f)) if is(f, &["attach"]) => true,
        Some((_, f)) if is(f, &["vacuum"]) => w.iter().any(|(_, s)| is(s, &["into"])),
        _ => false,
    })
}

/// Postgres: some statement of `text` is a `COPY` with anything but `STDIN` / `STDOUT`: `PROGRAM`
/// runs a shell command on the server, a file name reads or writes a file there.
pub fn copies_outside(text: &str) -> bool {
    split_words(text, Dialect::Postgres, true).1.iter().any(|w| {
        // The first top-level TO / FROM (both reserved) names the other end; a quoted name is no word.
        w.first().is_some_and(|(_, f)| is(f, &["copy"]))
            && w.iter().position(|(d, w)| *d == 0 && is(w, &["to", "from"])).is_some_and(|i| !w.get(i + 1).is_some_and(|(_, t)| is(t, &["stdin", "stdout"])))
    })
}

/// The SHOW prefix and its literal-only LIKE clause, for a bound MySQL pattern.
/// Leave WHERE expressions and statements with any other tokens untouched.
pub fn mysql_show_like(sql: &str) -> Option<(&str, &str)> {
    let (file, _, tokens) = lex(sql, Dialect::MySql, true);
    let [show, body @ .., like, "?"] = tokens.as_slice() else { return None };
    if file.statements.len() != 1 || !show.eq_ignore_ascii_case("show") || !like.eq_ignore_ascii_case("like") {
        return None;
    }
    let tables = match body {
        [full, rest @ ..] if full.eq_ignore_ascii_case("full") => rest,
        _ => body,
    };
    let supported = match tables {
        [t] if t.eq_ignore_ascii_case("tables") => true,
        [t, from, db] if t.eq_ignore_ascii_case("tables") => is(from, &["from", "in"]) && *db != "?",
        _ => match body {
            [v] => v.eq_ignore_ascii_case("variables"),
            [scope, v] => is(scope, &["session", "global", "local"]) && v.eq_ignore_ascii_case("variables"),
            _ => false,
        },
    };
    supported.then(|| sql.split_at(like.as_ptr() as usize - sql.as_ptr() as usize))
}

/// MySQL's transaction access mode protects tables. File operations are a
/// separate privilege. Check all depths and fail closed on executable comments.
pub fn mysql_agent_violation(text: &str) -> Option<&'static str> {
    executable_comment(text, Dialect::MySql).or_else(|| {
        split_words(text, Dialect::MySql, true).1.iter().find_map(|w| mysql_file_operation(w))
    })
}

fn mysql_file_operation(words: &[(u32, &str)]) -> Option<&'static str> {
    words.iter().any(|(_, w)| is(w, &["outfile", "dumpfile", "infile", "load_file"]))
        .then_some("MySQL file operations are not allowed")
}

/// Why a `read_only` connection must not run `text` (`None`: allowed). Client-side check by
/// statement text: reads (`Query` / `Read`) and harmless session / transaction statements pass,
/// everything else (including `SELECT … INTO`, `FOR UPDATE`, data-modifying `WITH`,
/// `EXPLAIN ANALYZE <DML>`, `PREPARE`, unknown words) is refused. Switches to read-write are
/// the caller's separate guard. A function that writes inside a SELECT is not seen here;
/// the server's read-only session stops it.
// ponytail: token check, not a parser; a CTE column named `delete` is a false refusal.
pub fn read_only_violation(text: &str, dialect: Dialect) -> Option<String> {
    if dialect == Dialect::Elastic {
        return es::requests(text).iter().find_map(es::read_only_violation);
    }
    if dialect == Dialect::Mongo {
        return mongo::read_only_violation(text);
    }
    if let Some(m) = executable_comment(text, dialect) {
        return Some(format!("Read-only connection: {m}"));
    }
    split_words(text, dialect, true).1.iter().find_map(|w| {
        if dialect == Dialect::MySql && let Some(m) = mysql_file_operation(w) {
            return Some(format!("Read-only connection: {m}"));
        }
        let &(_, first) = w.first()?;
        if classify(w) != Kind::Other {
            return None;
        }
        let second = w.get(1).map_or("", |&(_, s)| s);
        let ok = match first.to_ascii_lowercase().as_str() {
            // MariaDB `SET STATEMENT … FOR <any statement>` runs the statement after FOR.
            "set" => !w.iter().any(|(_, s)| is(s, &["password", "global", "persist", "persist_only", "statement"])),
            "start" => is(second, &["transaction"]),
            "reset" | "begin" | "commit" | "rollback" | "end" | "abort" | "savepoint" | "release" | "use" | "listen" | "unlisten" => true,
            _ => false,
        };
        (!ok).then(|| {
            let f = first.to_ascii_uppercase();
            if matches!(f.as_str(), "SELECT" | "WITH" | "TABLE" | "VALUES" | "EXPLAIN") {
                format!("Read-only connection: {f} that writes or takes locks (INTO, FOR UPDATE, data-modifying) is not allowed.")
            } else {
                format!("Read-only connection: {f} is not allowed.")
            }
        })
    })
}

/// MySQL / MariaDB run the text of `/*! … */` and `/*M! … */` as code, while the lexer here skips
/// it as a comment: the safety checks would not see a statement hidden there.
// ponytail: also catches `/*!` inside a string literal (a false refusal, never a miss).
fn executable_comment(text: &str, dialect: Dialect) -> Option<&'static str> {
    (dialect == Dialect::MySql && (text.contains("/*!") || text.contains("/*M!") || text.contains("/*m!")))
        .then_some("executable comments (/*! … */) are not allowed: the checks can't see the code inside.")
}

/// What the top level of a SELECT-like statement has, for the page wrapper.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TopLevel {
    /// `LIMIT`, `OFFSET` or `FETCH` outside parentheses.
    pub limit: bool,
    pub order_by: bool,
    /// `LOCK IN SHARE MODE` / `FOR UPDATE|SHARE`: a clause that must stay last.
    pub lock: bool,
    /// Byte offset of MySQL's `LOCK IN SHARE MODE`: a `LIMIT` goes before it.
    pub lock_at: Option<usize>,
    /// A `VALUES …` statement.
    pub values: bool,
    /// MySQL `SQL_CALC_FOUND_ROWS`: the next `SELECT FOUND_ROWS()` counts this very statement.
    pub found_rows: bool,
    /// MySQL `PROCEDURE ANALYSE()`: takes no `LIMIT` after it and no place in a subquery.
    pub procedure: bool,
}

pub fn top_level(text: &str, dialect: Dialect) -> TopLevel {
    if !dialect.is_sql() {
        return TopLevel::default();
    }
    let (_, all) = split_words(text, dialect, true);
    let words = all.first().map(Vec::as_slice).unwrap_or_default();
    let top: Vec<&str> = words.iter().filter(|(d, _)| *d == 0).map(|(_, w)| *w).collect();
    let my = dialect == Dialect::MySql;
    TopLevel {
        limit: top.iter().any(|w| is(w, &["limit", "offset", "fetch"])),
        order_by: top.windows(2).any(|p| is(p[0], &["order"]) && is(p[1], &["by"])),
        lock: top.iter().any(|w| is(w, &["lock", "for"])),
        lock_at: top.windows(2).rfind(|p| my && is(p[0], &["lock"]) && is(p[1], &["in"])).map(|p| offset_in(text, p[0])),
        values: top.first().is_some_and(|w| is(w, &["values"])),
        found_rows: my && outer_modifiers(words).any(|w| is(w, &["sql_calc_found_rows"])),
        procedure: my && top.windows(2).any(|p| is(p[0], &["procedure"]) && is(p[1], &["analyse"])),
    }
}

/// Words are slices of the text they were split from: their offsets come from the pointers.
fn offset_in(text: &str, word: &str) -> usize {
    word.as_ptr() as usize - text.as_ptr() as usize
}

/// MySQL `SELECT` modifiers that only the outermost `SELECT` may have ("Incorrect usage/placement").
const OUTER_MODIFIERS: &[&str] = &["sql_no_cache", "sql_cache", "sql_calc_found_rows", "sql_buffer_result", "high_priority"];

/// The [`OUTER_MODIFIERS`] of a statement: the words right after a `SELECT`, among its other modifiers.
fn outer_modifiers<'w, 'a>(words: &'w [(u32, &'a str)]) -> impl Iterator<Item = &'a str> + 'w {
    let mut in_modifiers = false;
    words.iter().map(|(_, w)| *w).filter(move |w| {
        let outer = is(w, OUTER_MODIFIERS);
        let other = is(w, &["select", "all", "distinct", "distinctrow", "straight_join", "sql_small_result", "sql_big_result"]);
        in_modifiers = is(w, &["select"]) || (in_modifiers && (outer || other));
        in_modifiers && outer
    })
}

/// `text` (one statement) as it can stand in a subquery: without MySQL's outermost-only `SELECT`
/// modifiers (`SQL_NO_CACHE`, `SQL_CALC_FOUND_ROWS`, …). None of them changes the rows.
pub fn as_subquery(text: &str, dialect: Dialect) -> Cow<'_, str> {
    if dialect != Dialect::MySql {
        return Cow::Borrowed(text);
    }
    let (_, all) = split_words(text, dialect, true);
    let (mut out, mut from) = (String::new(), 0);
    for w in outer_modifiers(all.first().map(Vec::as_slice).unwrap_or_default()) {
        let at = offset_in(text, w);
        out.push_str(&text[from..at]);
        from = at + w.len();
    }
    if from == 0 {
        return Cow::Borrowed(text);
    }
    out.push_str(&text[from..]);
    Cow::Owned(out)
}

/// Byte range in `text` (one statement) of the select list of a plain `SELECT`: after `SELECT`
/// (and `DISTINCT` / `ALL`) up to the top-level clause that ends it (`FROM`, `WHERE`, …) or the
/// end, without surrounding whitespace (empty when the list is). `None` for any other statement.
pub fn select_list(text: &str, dialect: Dialect) -> Option<Range<usize>> {
    if !dialect.is_sql() {
        return None;
    }
    let (_, all) = split_words(text, dialect, true);
    let off = |w: &str| offset_in(text, w);
    let top: Vec<&str> = all.first()?.iter().filter(|(d, _)| *d == 0).map(|(_, w)| *w).collect();
    if !is(top.first()?, &["select"]) {
        return None;
    }
    let lead = 1 + usize::from(top.get(1).is_some_and(|w| is(w, &["distinct", "all"])));
    let start = off(top[lead - 1]) + top[lead - 1].len();
    let ends = ["from", "into", "where", "group", "having", "window", "order", "limit", "offset", "fetch", "for", "union", "intersect", "except", "lock"];
    let end = top[lead..].iter().find(|w| is(w, &ends)).map_or(text.len(), |w| off(w));
    let list = &text[start..end];
    let stop = start + list.trim_end().len();
    Some((start + list.len() - list.trim_start().len()).min(stop)..stop)
}

fn reason(words: &[(u32, &str)]) -> Option<&'static str> {
    let &(_, first) = words.first()?;
    if let Some((inner, runs)) = explain_inner(words) {
        return if runs { reason(inner) } else { None };
    }
    if is(first, &["drop", "truncate", "alter"]) {
        return Some(match first.to_ascii_lowercase().as_str() {
            "drop" => "DROP",
            "truncate" => "TRUNCATE",
            _ => "ALTER",
        });
    }
    if !is(first, &["update", "delete", "with"]) {
        return None; // SELECT … FOR UPDATE and the like
    }
    let top: Vec<&str> = words.iter().filter(|(d, _)| *d == 0).map(|(_, w)| *w).collect();
    let at = top.iter().position(|w| is(w, &["update", "delete"]))?;
    if top[at..].iter().any(|w| is(w, &["where"])) {
        return None;
    }
    Some(if is(top[at], &["update"]) { "UPDATE without WHERE" } else { "DELETE without WHERE" })
}

fn line_end(b: &[u8], i: usize) -> usize {
    b[i..].iter().position(|&c| c == b'\n').map_or(b.len(), |p| i + p)
}

fn is_word_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c >= 0x80
}

fn word_end(b: &[u8], i: usize) -> usize {
    let n = b[i..].iter().position(|&c| !(c.is_ascii_alphanumeric() || c == b'_' || c == b'$' || c >= 0x80));
    n.map_or(b.len(), |n| i + n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use Dialect::{MySql as MY, Postgres as PG};

    #[test]
    fn read_only_violations() {
        for (sql, d, want) in [
            ("SELECT 1", PG, true),
            ("WITH a AS (SELECT 1) SELECT * FROM a", PG, true),
            ("TABLE t", PG, true),
            ("VALUES (1)", PG, true),
            ("SHOW tables", MY, true),
            ("DESCRIBE t", MY, true),
            ("EXPLAIN UPDATE t SET a = 1", PG, true),
            ("EXPLAIN ANALYZE SELECT 1", PG, true),
            ("SET search_path = a", PG, true),
            ("SET NAMES utf8mb4", MY, true),
            ("RESET search_path", PG, true),
            ("BEGIN", PG, true),
            ("START TRANSACTION READ ONLY", MY, true),
            ("COMMIT; ROLLBACK; SAVEPOINT a; RELEASE a", PG, true),
            ("USE shop", MY, true),
            ("LISTEN ch", PG, true),
            ("-- c\nSELECT 'delete'; SELECT 2", PG, true),
            ("", PG, true),
            ("SELECT * INTO t2 FROM t", PG, false),
            ("SELECT * FROM t FOR UPDATE", PG, false),
            ("WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d", PG, false),
            ("EXPLAIN ANALYZE UPDATE t SET a = 1", PG, false),
            ("INSERT INTO t VALUES (1)", PG, false),
            ("UPDATE t SET a = 1", MY, false),
            ("DELETE FROM t", PG, false),
            ("REPLACE INTO t VALUES (1)", MY, false),
            ("MERGE INTO t USING s ON true WHEN MATCHED THEN DELETE", PG, false),
            ("DROP TABLE t", PG, false),
            ("CREATE TABLE t (a int)", PG, false),
            ("ALTER TABLE t ADD c int", PG, false),
            ("TRUNCATE t", PG, false),
            ("RENAME TABLE a TO b", MY, false),
            ("GRANT ALL ON t TO u", PG, false),
            ("COMMENT ON TABLE t IS 'x'", PG, false),
            ("CALL p()", MY, false),
            ("DO $$ begin end $$", PG, false),
            ("COPY t FROM '/x'", PG, false),
            ("LOAD DATA INFILE 'x' INTO TABLE t", MY, false),
            ("LOCK TABLES t WRITE", MY, false),
            ("VACUUM", PG, false),
            ("ANALYZE t", PG, false),
            ("REFRESH MATERIALIZED VIEW v", PG, false),
            ("PREPARE p AS DELETE FROM t", PG, false),
            ("EXECUTE p", PG, false),
            ("DISCARD ALL", PG, false),
            ("SET PASSWORD = 'x'", MY, false),
            ("SET GLOBAL max_connections = 1", MY, false),
            ("START REPLICA", MY, false),
            ("SELECT 1; UPDATE t SET a = 1", PG, false),
            ("FROBNICATE", PG, false),
        ] {
            assert_eq!(read_only_violation(sql, d).is_none(), want, "{sql}");
        }
        assert_eq!(read_only_violation("update t set a = 1", PG).unwrap(), "Read-only connection: UPDATE is not allowed.");
        assert!(read_only_violation("SET STATEMENT max_statement_time = 1 FOR DELETE FROM t", MY).is_some());
        assert!(read_only_violation("SET statement_timeout = 1000", PG).is_none());
        // MySQL runs executable comments; the lexer skips them, so the checks refuse them.
        for sql in ["SELECT 1 /*! ; DELETE FROM t */", "SHOW TABLES /*!50000 ; DROP TABLE t */", "SELECT 1 /*M! ; DELETE FROM t */"] {
            assert!(read_only_violation(sql, MY).unwrap().contains("executable comments"), "{sql}");
        }
        assert!(read_only_violation("SELECT 1 /* plain */", MY).is_none());
        assert!(read_only_violation("SELECT 1 /*! not mysql */", PG).is_none());
        for word in ["OUTFILE", "dumpfile", "INFILE", "LoAd_FiLe"] {
            assert!(mysql_agent_violation(word).is_some());
            assert!(read_only_violation(word, MY).is_some());
        }
        assert!(mysql_agent_violation("SELECT 'outfile', `infile` FROM t /* load_file */").is_none());
    }

    #[test]
    fn sqlite() {
        let lt = Dialect::Sqlite;
        assert_eq!(texts(r"SELECT 'a\'; SELECT [x;y] FROM t # z; SELECT 2", lt), [r"SELECT 'a\'", "SELECT [x;y] FROM t # z", "SELECT 2"]);
        assert_eq!(texts("SELECT 1 --x\n; SELECT 2", lt), ["SELECT 1", "SELECT 2"]);
        let trig = "CREATE TEMP TRIGGER t AFTER INSERT ON a WHEN new.x > 0 BEGIN\n  UPDATE b SET n = CASE WHEN n > 0 THEN n END;\n  DELETE FROM c;\nEND";
        assert_eq!(texts(&format!("{trig};\nSELECT 1;"), lt), [trig, "SELECT 1"]);
        assert_eq!(texts("BEGIN; SELECT 1; END;", lt), ["BEGIN", "SELECT 1", "END"]);
        let kind = |sql: &str| split(sql, lt).statements[0].kind;
        for (sql, k) in [
            ("PRAGMA table_info(t)", Kind::Read),
            ("PRAGMA main.table_info('t')", Kind::Read),
            ("PRAGMA user_version", Kind::Read),
            ("PRAGMA foreign_keys", Kind::Read),
            ("PRAGMA foreign_keys = ON", Kind::Other),
            ("PRAGMA main.user_version = 3", Kind::Other),
            ("PRAGMA journal_mode(WAL)", Kind::Other),
            ("PRAGMA optimize", Kind::Other),
            ("PRAGMA wal_checkpoint(TRUNCATE)", Kind::Other),
            ("EXPLAIN QUERY PLAN SELECT * FROM t", Kind::Read),
            ("ATTACH 'x.db' AS x", Kind::Other),
        ] {
            assert_eq!(kind(sql), k, "{sql}");
        }
        assert!(read_only_violation("PRAGMA table_info(t)", lt).is_none());
        assert!(read_only_violation("PRAGMA query_only = 0", lt).is_some());
        assert!(read_only_violation("VACUUM", lt).is_some());
        assert_eq!(destructive_reason("DELETE FROM [t]", lt), Some("DELETE without WHERE"));
        assert!(is_explain("EXPLAIN QUERY PLAN SELECT 1", lt));
    }

    fn texts(src: &str, d: Dialect) -> Vec<&str> {
        split(src, d).statements.iter().map(|s| s.text(src)).collect()
    }

    #[test]
    fn mysql_show_like_recognizes_only_bound_pattern_clauses() {
        for sql in [
            "SHOW TABLES LIKE ?", "show full tables from `my db` like ?", "SHOW TABLES IN db LIKE ?",
            "SHOW VARIABLES LIKE ?", "SHOW SESSION VARIABLES /* info */ LIKE /* pattern */ ?",
        ] {
            let (prefix, clause) = mysql_show_like(sql).unwrap();
            assert_eq!(format!("{prefix}{clause}"), sql);
            assert!(clause.to_lowercase().starts_with("like "));
        }
        for sql in ["SELECT name LIKE ?", "SHOW TABLES WHERE name LIKE ?", "SHOW TABLES LIKE '?'", "SHOW TABLES LIKE ?; SELECT 1", "SHOW VARIABLES LIKE ? + 1"] {
            assert_eq!(mysql_show_like(sql), None);
        }
    }

    #[test]
    fn splits() {
        let cases: &[(&str, Dialect, &str, &[&str])] = &[
            ("basic", PG, "SELECT 1; SELECT 2;", &["SELECT 1", "SELECT 2"]),
            ("last without delimiter", PG, "SELECT 1;\nSELECT 2", &["SELECT 1", "SELECT 2"]),
            ("empty statements skipped", PG, ";;\n ; SELECT 1;;", &["SELECT 1"]),
            ("empty file", PG, " \n-- only a comment\n", &[]),
            ("semicolon in string", PG, "SELECT ';'; SELECT 2", &["SELECT ';'", "SELECT 2"]),
            ("doubled quote", PG, "SELECT 'it''s;'; SELECT 2", &["SELECT 'it''s;'", "SELECT 2"]),
            ("pg backslash is literal", PG, r"SELECT 'a\'; SELECT 2", &[r"SELECT 'a\'", "SELECT 2"]),
            ("pg E-string escapes", PG, r"SELECT E'a\';b'; SELECT 2", &[r"SELECT E'a\';b'", "SELECT 2"]),
            ("mysql backslash escapes", MY, r"SELECT 'a\';b'; SELECT 2", &[r"SELECT 'a\';b'", "SELECT 2"]),
            ("mysql double-quoted string", MY, r#"SELECT "a\";b"; SELECT 2"#, &[r#"SELECT "a\";b""#, "SELECT 2"]),
            ("pg quoted identifier", PG, r#"SELECT 1 AS "a;""b"; SELECT 2"#, &[r#"SELECT 1 AS "a;""b""#, "SELECT 2"]),
            ("backticks", MY, "SELECT `a;b` FROM t; SELECT 2", &["SELECT `a;b` FROM t", "SELECT 2"]),
            ("line comment", PG, "SELECT 1 -- x;\n; SELECT 2", &["SELECT 1", "SELECT 2"]),
            ("comment inside statement kept", PG, "SELECT 1 -- x;\nFROM t;", &["SELECT 1 -- x;\nFROM t"]),
            ("leading comments excluded", PG, "-- head\n/* c; */\nSELECT 1;", &["SELECT 1"]),
            ("trailing block comment excluded", PG, "SELECT 1 /* ; */;", &["SELECT 1"]),
            ("mysql hash comment", MY, "SELECT 1 # x;\n; SELECT 2", &["SELECT 1", "SELECT 2"]),
            ("hash is an operator in pg", PG, "SELECT a # b; SELECT 2", &["SELECT a # b", "SELECT 2"]),
            ("mysql -- needs a space", MY, "SELECT 1--1;\nSELECT 2", &["SELECT 1--1", "SELECT 2"]),
            ("pg nested block comment", PG, "/* a /* ; */ ; */ SELECT 1; SELECT 2", &["SELECT 1", "SELECT 2"]),
            ("mysql block comments don't nest", MY, "/* a /* ; */ SELECT 1; SELECT 2", &["SELECT 1", "SELECT 2"]),
            (
                "dollar quote",
                PG,
                "CREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql; SELECT 2",
                &["CREATE FUNCTION f() RETURNS int AS $$ SELECT 1; $$ LANGUAGE sql", "SELECT 2"],
            ),
            (
                "tagged dollar quote",
                PG,
                "DO $body$ BEGIN PERFORM '$$;'; END $body$; SELECT 2",
                &["DO $body$ BEGIN PERFORM '$$;'; END $body$", "SELECT 2"],
            ),
            ("params aren't dollar quotes", PG, "SELECT $1; SELECT $2", &["SELECT $1", "SELECT $2"]),
            ("dollar inside identifier", PG, "SELECT a$b$c; SELECT 2", &["SELECT a$b$c", "SELECT 2"]),
            (
                "delimiter",
                MY,
                "DELIMITER //\nCREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END //\nDELIMITER ;\nSELECT 3;",
                &["CREATE PROCEDURE p() BEGIN SELECT 1; SELECT 2; END", "SELECT 3"],
            ),
            (
                "delimiter ends a pending statement, any case",
                MY,
                "SELECT 1\n  delimiter $$\nSELECT 2$$",
                &["SELECT 1", "SELECT 2"],
            ),
            ("delimiter is plain sql in pg", PG, "DELIMITER //\nSELECT 1;", &["DELIMITER //\nSELECT 1"]),
            (
                "crlf",
                PG,
                "SELECT 1;\r\n-- c\r\nSELECT\r\n  2;\r\n",
                &["SELECT 1", "SELECT\r\n  2"],
            ),
            ("utf-8", PG, "SELECT 'привіт;' AS назва; SELECT 2", &["SELECT 'привіт;' AS назва", "SELECT 2"]),
        ];
        for (name, d, src, want) in cases {
            assert_eq!(texts(src, *d), *want, "{name}");
        }
    }

    #[test]
    fn kinds() {
        let cases: &[(&str, Kind)] = &[
            ("select 1", Kind::Query),
            ("(SELECT 1) UNION (SELECT 2)", Kind::Query),
            ("TABLE t", Kind::Query),
            ("VALUES (1), (2)", Kind::Query),
            ("WITH a AS (SELECT 1) SELECT * FROM a", Kind::Query),
            ("WITH RECURSIVE t(n) AS (VALUES (1) UNION ALL SELECT n + 1 FROM t) SELECT * FROM t", Kind::Query),
            ("SELECT 'into', \"for\" FROM t -- into\n", Kind::Query),
            ("SELECT substring(a FOR 2), substring(a FOR key) FROM t", Kind::Query),
            // Parentheses hide nothing: MySQL 5.7 writes the file.
            ("SELECT * FROM (SELECT 1 INTO x) q", Kind::Other),
            ("(SELECT 'x' INTO OUTFILE '/tmp/f')", Kind::Other),
            ("((SELECT 1 INTO DUMPFILE '/tmp/f'))", Kind::Other),
            ("(SELECT * FROM t FOR UPDATE)", Kind::Other),
            ("SELECT * FROM (SELECT * FROM t FOR KEY SHARE) q", Kind::Other),
            ("EXPLAIN ANALYZE (WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a)", Kind::Other),
            ("EXPLAIN (ANALYZE) (SELECT 1)", Kind::Read),
            ("EXPLAIN (WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a)", Kind::Read),
            ("WITH a AS (DELETE FROM t RETURNING *) SELECT * FROM a", Kind::Other),
            ("WITH a AS (SELECT 1) INSERT INTO t SELECT * FROM a", Kind::Other),
            ("SELECT * INTO new_t FROM t", Kind::Other),
            ("SELECT * FROM t FOR UPDATE", Kind::Other),
            ("SELECT * FROM t FOR NO KEY UPDATE", Kind::Other),
            ("SHOW tables", Kind::Read),
            ("EXPLAIN SELECT 1", Kind::Read),
            ("EXPLAIN ANALYZE SELECT 1", Kind::Read),
            ("EXPLAIN (ANALYZE) WITH a AS (SELECT 1) SELECT * FROM a", Kind::Read),
            ("EXPLAIN DELETE FROM t", Kind::Read),
            ("EXPLAIN (VERBOSE, COSTS OFF) UPDATE t SET a = 1", Kind::Read),
            ("EXPLAIN ANALYZE DELETE FROM t", Kind::Other),
            ("EXPLAIN ANALYZE VERBOSE UPDATE t SET a = 1", Kind::Other),
            ("EXPLAIN (ANALYZE, BUFFERS) INSERT INTO t VALUES (1)", Kind::Other),
            ("ANALYZE SELECT 1", Kind::Other),
            ("DESCRIBE t", Kind::Read),
            ("INSERT INTO t VALUES (1) RETURNING id", Kind::Other),
            ("UPDATE t SET a = 1", Kind::Other),
            ("CALL p()", Kind::Other),
        ];
        for (src, want) in cases {
            assert_eq!(split(src, PG).statements[0].kind, *want, "{src}");
        }
    }

    #[test]
    fn fingerprints() {
        let same = |a: &str, b: &str, d| fingerprint(a, d) == fingerprint(b, d);
        let marked = "DELETE FROM orders\nWHERE id = :id AND note <> 'x'";
        for same_one in ["delete from orders where id=125 and note<>'other'", "DELETE /* hi */ FROM \"orders\" WHERE id = :'x' AND note <> $$y$$ -- z", "DELETE FROM orders WHERE id = 5 AND note <> E'a\\'b'"] {
            assert!(same(marked, same_one, PG), "{same_one}: {}", fingerprint(same_one, PG));
        }
        for other in ["DELETE FROM users WHERE id = 1 AND note <> 'x'", "DELETE FROM orders WHERE id > 1 AND note <> 'x'", "DELETE FROM orders WHERE id = 1"] {
            assert!(!same(marked, other, PG), "{other}");
        }
        assert!(same("DELETE FROM `t` WHERE a = \"x\"", "delete from t where a = 'y'", MY));
        assert!(same("SELECT 'é' AS é", "select 'ї' as É", PG));
        assert!(same("POST /i/_delete_by_query\n{\"query\": {}}", "post i/_delete_by_query\n# c\n{ \"query\":{} }", Dialect::Elastic));
        assert!(same("db.t.deleteMany({a: 1})", "db.t.deleteMany( { 'a': 1 } )", Dialect::Mongo));
        assert!(!same("db.t.deleteMany({a: 1})", "db.t.deleteMany({a: 2})", Dialect::Mongo));
    }

    #[test]
    fn copy_outside_the_connection() {
        for sql in [
            "COPY (SELECT 1) TO PROGRAM 'id'",
            "copy t from /* x */ program 'curl x'",
            "COPY t (a, b) FROM '/etc/passwd'",
            "COPY (SELECT a FROM stdin) TO E'/tmp/x' WITH (FORMAT csv)",
            "COPY stdin TO $$/tmp/x$$",
            "SELECT 1; COPY t TO PROGRAM 'id'",
        ] {
            assert!(copies_outside(sql), "{sql}");
        }
        for sql in ["COPY t TO STDOUT", "COPY t (a) FROM stdin WITH (FORMAT csv)", "COPY (SELECT a FROM t) TO STDOUT", "SELECT 'COPY t TO PROGRAM'", "SELECT copy FROM program"] {
            assert!(!copies_outside(sql), "{sql}");
        }
    }

    #[test]
    fn protected_confirm_only_for_non_reads() {
        assert!(!Kind::Query.needs_protected_confirm() && !Kind::Read.needs_protected_confirm());
        assert!(Kind::Other.needs_protected_confirm());
    }

    #[test]
    fn lines_and_cursor() {
        let src = "-- head\n\nSELECT 1;\n\n-- between\nSELECT\n2; SELECT 3";
        let f = split(src, PG);
        assert_eq!(f.statements.iter().map(|s| s.line).collect::<Vec<_>>(), [3, 6, 7]);
        let at = |needle: &str| f.statement_at(src.find(needle).unwrap()).unwrap().text(src);
        assert_eq!(at("head"), "SELECT 1"); // before the first statement
        assert_eq!(at("SELECT 1"), "SELECT 1");
        assert_eq!(at("between"), "SELECT 1"); // comment between statements: the previous one
        assert_eq!(at("2;"), "SELECT\n2");
        assert_eq!(at("SELECT 3"), "SELECT 3");
        assert_eq!(f.statement_at(src.len()).unwrap().text(src), "SELECT 3");
        assert_eq!(split("", PG).statement_at(0), None);
    }

    #[test]
    fn database_directive_parses_and_rewrites() {
        let f = split("-- @connection c\n-- @database app\nSELECT 1;\n-- @database late\nSELECT 2;", PG);
        assert_eq!(f.database.as_deref(), Some("app"));
        assert_eq!(f.connection.as_deref(), Some("c"));
        assert!(f.diagnostics.iter().any(|d| d.message.contains("`@database` applies only at the top")));
        let r = |src: &str, n| rewrite_database(src, PG, n);
        assert_eq!(r("-- @database a\nSELECT 1;", Some("b")).unwrap(), "-- @database b\nSELECT 1;");
        assert_eq!(r("--  @database  a \r\nSELECT 1;\r\n", Some("b")).unwrap(), "--  @database  b \r\nSELECT 1;\r\n");
        assert_eq!(r("-- @connection c\r\n-- @database a\r\nSELECT 1;", None).unwrap(), "-- @connection c\r\nSELECT 1;");
        assert_eq!(r("SELECT 1;\n-- @database a\nSELECT 2;", Some("b")), None);
        assert_eq!(r("-- @connection c\nSELECT 1;", Some("b")), None);
        assert_eq!(split("-- @database\nSELECT 1;", PG).database, None);
    }

    #[test]
    fn rewrite_connection_keeps_the_rest_of_the_line() {
        let r = |src: &str, n| rewrite_connection(src, PG, n);
        assert_eq!(r("-- @connection dev\nSELECT 1;", Some("prod")).unwrap(), "-- @connection prod\nSELECT 1;");
        assert_eq!(r("--   @connection   dev  \r\nSELECT 1;\r\n", Some("a-b")).unwrap(), "--   @connection   a-b  \r\nSELECT 1;\r\n");
        assert_eq!(r("-- hi\n\n  -- @connection dev\nSELECT 1;", Some("x")).unwrap(), "-- hi\n\n  -- @connection x\nSELECT 1;");
        assert_eq!(r("-- hi\n-- @connection dev\r\n-- @name n\nSELECT 1;", None).unwrap(), "-- hi\n-- @name n\nSELECT 1;");
        assert_eq!(r("-- @connection dev", None).unwrap(), "");
        // Not a top-of-file directive (after a statement): nothing to rewrite.
        assert_eq!(r("SELECT 1;\n-- @connection dev\nSELECT 2;", Some("x")), None);
        assert_eq!(r("SELECT 1;", None), None);
    }

    #[test]
    fn set_connection_and_database_write_the_directives() {
        let c = |src: &str, n| set_connection(src, PG, n);
        // Inserted first, replaced, removed; the same name changes nothing.
        assert_eq!(c("SELECT 1;\n", Some("dev")), "-- @connection dev\nSELECT 1;\n");
        assert_eq!(c("", Some("dev")), "-- @connection dev\n");
        assert_eq!(c("-- @connection dev\nSELECT 1;", Some("prod")), "-- @connection prod\nSELECT 1;");
        assert_eq!(c("-- @connection dev\nSELECT 1;", None), "SELECT 1;");
        assert_eq!(c("SELECT 1;", None), "SELECT 1;");
        // Another connection drops the database line (it belonged to the old server); the same one keeps it.
        assert_eq!(c("-- @connection dev\n-- @database app\nSELECT 1;", Some("prod")), "-- @connection prod\nSELECT 1;");
        assert_eq!(c("-- @connection dev\n-- @database app\nSELECT 1;", Some("dev")), "-- @connection dev\n-- @database app\nSELECT 1;");
        assert_eq!(c("-- @database app\nSELECT 1;", Some("dev")), "-- @connection dev\nSELECT 1;");

        let d = |src: &str, n| set_database(src, PG, n);
        // Right after `-- @connection` (CRLF kept), else first; replaced; removed.
        assert_eq!(d("-- @connection dev\nSELECT 1;", Some("app")), "-- @connection dev\n-- @database app\nSELECT 1;");
        assert_eq!(d("-- @name n\n-- @connection dev\r\nSELECT 1;", Some("app")), "-- @name n\n-- @connection dev\r\n-- @database app\nSELECT 1;");
        assert_eq!(d("-- @connection dev", Some("app")), "-- @connection dev\n-- @database app\n");
        assert_eq!(d("SELECT 1;", Some("app")), "-- @database app\nSELECT 1;");
        assert_eq!(d("-- @connection dev\n-- @database a\nSELECT 1;", Some("b")), "-- @connection dev\n-- @database b\nSELECT 1;");
        assert_eq!(d("-- @connection dev\n-- @database a\nSELECT 1;", None), "-- @connection dev\nSELECT 1;");
        assert_eq!(d("SELECT 1;", None), "SELECT 1;");
        // What the splitter then reads back.
        let f = split(&d(&c("SELECT 1;", Some("dev")), Some("app")), PG);
        assert_eq!((f.connection.as_deref(), f.database.as_deref(), f.statements.len()), (Some("dev"), Some("app"), 1));
    }

    #[test]
    fn directives() {
        let src = "-- @connection dev-pg\n\n-- @name users_by_day\n-- @page-size 50\n-- @confirm\n-- plain\nSELECT 1\n-- @name ignored\n;\nSELECT 2;";
        let f = split(src, PG);
        assert_eq!(f.connection.as_deref(), Some("dev-pg"));
        let s = &f.statements[0];
        assert_eq!((s.name.as_deref(), s.page_size, s.confirm), (Some("users_by_day"), Some(50), true));
        assert_eq!(s.label(src), "users_by_day");
        let s = &f.statements[1];
        assert_eq!((s.name.as_deref(), s.page_size, s.confirm), (None, None, false));
        assert_eq!(s.label(src), "SELECT 2");
        assert!(f.diagnostics.is_empty(), "{:?}", f.diagnostics);
    }

    #[test]
    fn directive_warnings() {
        let src = "SELECT 1;\n-- @connection x\n-- @page-size zero\n-- @nmae a\n-- @name\nSELECT 2;";
        let f = split(src, PG);
        let msgs: Vec<_> = f.diagnostics.iter().map(|d| (d.severity, src[d.range.clone()].to_string())).collect();
        let w = Severity::Warning;
        assert_eq!(
            msgs,
            [
                (w, "-- @connection x".into()),
                (w, "-- @page-size zero".into()),
                (w, "-- @nmae a".into()),
                (w, "-- @name".into())
            ]
        );
        assert_eq!(f.connection, None);
    }

    #[test]
    fn unclosed() {
        for (src, d, msg) in [
            ("SELECT 1; SELECT 'abc", PG, "Unclosed '"),
            ("SELECT 1; SELECT `abc", MY, "Unclosed `"),
            ("SELECT 1; /* abc", PG, "Unclosed /* comment"),
            ("SELECT 1; DO $f$ BEGIN", PG, "Unclosed $f$"),
            ("DELIMITER\nSELECT 1", MY, "DELIMITER needs a value"),
        ] {
            let f = split(src, d);
            assert_eq!(f.diagnostics.len(), 1, "{src}");
            assert_eq!((f.diagnostics[0].severity, f.diagnostics[0].message.as_str()), (Severity::Error, msg), "{src}");
        }
        // The rest of the file stays one statement.
        assert_eq!(texts("SELECT 'a; b", PG), ["SELECT 'a; b"]);
    }

    #[test]
    fn update_and_delete_without_where_warn() {
        let src = "UPDATE t SET a = 1;\nDELETE FROM t WHERE id = 1;\nupdate t set a = 1 where id = 1;\nDELETE FROM u";
        let f = split(src, PG);
        let got: Vec<_> = f.diagnostics.iter().map(|d| (d.severity, &src[d.range.clone()], d.message.as_str())).collect();
        assert_eq!(
            got,
            [
                (Severity::Warning, "UPDATE", "UPDATE without WHERE: every row changes"),
                (Severity::Warning, "DELETE", "DELETE without WHERE: every row deletes")
            ]
        );
        assert!(split("DROP TABLE t; EXPLAIN DELETE FROM t", PG).diagnostics.is_empty());
    }

    #[test]
    fn select_lists() {
        fn list(s: &str) -> Option<&str> {
            select_list(s, PG).map(|r| &s[r])
        }
        assert_eq!(list("SELECT * FROM t"), Some("*"));
        assert_eq!(list("select distinct a, b\n  from t where x"), Some("a, b"));
        // A FROM inside parentheses or a string is not the end.
        assert_eq!(list("SELECT (SELECT max(x) FROM u) AS m, 'from' FROM t"), Some("(SELECT max(x) FROM u) AS m, 'from'"));
        assert_eq!(list("SELECT 1"), Some("1"));
        assert_eq!(list("SELECT "), Some(""));
        assert_eq!(list("SELECT a ORDER BY a"), Some("a"));
        assert_eq!(list("UPDATE t SET a = 1"), None);
        assert_eq!(list("WITH x AS (SELECT 1) SELECT * FROM x"), None);
    }

    #[test]
    fn top_level_clauses() {
        let tl = |s: &str, d| top_level(s, d);
        assert_eq!(tl("SELECT 1", MY), TopLevel::default());
        assert!(tl("SELECT a FROM t ORDER BY a DESC", MY).order_by);
        assert!(!tl("SELECT a FROM t ORDER BY a DESC", MY).limit);
        assert!(tl("SELECT a FROM t LIMIT 5", MY).limit);
        assert!(tl("SELECT a FROM t LIMIT 5, 10 -- x", MY).limit);
        // Nested, quoted and commented ones are not top-level.
        let nested = tl("SELECT 'limit', `order` FROM (SELECT a FROM t ORDER BY a LIMIT 1) x /* limit */ -- order by", MY);
        assert_eq!((nested.limit, nested.order_by), (false, false));
        assert!(tl("SELECT a FROM t ORDER BY a FETCH FIRST 3 ROWS ONLY", MY).limit);
        assert!(tl("SELECT a FROM t LOCK IN SHARE MODE", MY).lock);
        assert_eq!(tl("SELECT a FROM t LOCK IN SHARE MODE", MY).lock_at, Some(16));
        assert_eq!(tl("SELECT a FROM t FOR UPDATE", MY).lock_at, None);
        assert!(tl("SELECT DISTINCT SQL_CALC_FOUND_ROWS a FROM t", MY).found_rows);
        assert!(!tl("SELECT a, 'SQL_CALC_FOUND_ROWS' FROM t", MY).found_rows);
        assert!(tl("SELECT a FROM t PROCEDURE ANALYSE()", MY).procedure);
        assert!(tl("VALUES ROW(1)", MY).values);
        assert!(tl("(SELECT 1) UNION (SELECT 2) ORDER BY 1", MY).order_by);
    }

    #[test]
    fn outermost_select_modifiers_leave_a_subquery() {
        for (sql, want) in [
            ("SELECT SQL_NO_CACHE a FROM t", "SELECT  a FROM t"),
            ("select distinct sql_calc_found_rows High_Priority a from t", "select distinct   a from t"),
            ("(SELECT SQL_NO_CACHE a FROM t) UNION (SELECT 1)", "(SELECT  a FROM t) UNION (SELECT 1)"),
            // Only as modifiers: not names, strings, comments.
            ("SELECT a, sql_cache FROM t -- SQL_NO_CACHE", "SELECT a, sql_cache FROM t -- SQL_NO_CACHE"),
            ("SELECT `sql_cache`, 'SQL_NO_CACHE' FROM t", "SELECT `sql_cache`, 'SQL_NO_CACHE' FROM t"),
        ] {
            assert_eq!(as_subquery(sql, MY), want);
        }
        assert_eq!(as_subquery("SELECT sql_cache FROM t", PG), "SELECT sql_cache FROM t");
    }

    #[test]
    fn destructive() {
        for (sql, d, want) in [
            ("DELETE FROM t", PG, true),
            ("delete from t where id = 1", PG, false),
            ("UPDATE t SET a = 1", PG, true),
            ("UPDATE t SET a = (SELECT 1 FROM u WHERE u.id = 1)", PG, true), // the WHERE is a subquery's
            ("UPDATE t SET a = 1 WHERE id IN (SELECT id FROM u)", PG, false),
            ("-- where\nDELETE FROM t /* where */", PG, true),
            ("UPDATE t SET a = 'where'", PG, true),
            ("UPDATE t SET a = $q$ where $q$", PG, true),
            ("WITH x AS (SELECT 1) DELETE FROM t", PG, true),
            ("WITH x AS (SELECT 1) DELETE FROM t WHERE id = 1", PG, false),
            ("WITH x AS (SELECT 1) SELECT * FROM x", PG, false),
            ("DROP TABLE t", PG, true),
            ("TRUNCATE t", MY, true),
            ("ALTER TABLE t ADD c int", MY, true),
            ("SELECT * FROM t FOR UPDATE", PG, false),
            ("SELECT 'drop table'", PG, false),
            ("INSERT INTO t VALUES (1)", PG, false),
            ("DELETE FROM `where`", MY, true),
            ("", PG, false),
            ("UPDATE t SET a = $1", PG, true),
            ("UPDATE t SET a = $1 WHERE id = $2", PG, false),
            ("INSERT INTO t VALUES (1) ON CONFLICT DO UPDATE SET a = 1", PG, false),
            (r"UPDATE t SET a = 'it\'s where' ", MY, true),
            ("DELETE FROM t # where\n", MY, true),
            ("DELETE FROM t WHERE a = `where`", MY, false),
            // The main lexer's string rules: Postgres E'…' and MySQL backslash escapes.
            (r"UPDATE t SET a = E'\' where '", PG, true),
            (r"UPDATE t SET a = e'\' where ' WHERE id = 1", PG, false),
            (r#"UPDATE t SET a = "\" where ""#, MY, true),
            (r"UPDATE t SET a = '\' where '", MY, true),
            (r"UPDATE t SET a = 'a\' where '", PG, false), // a backslash is a plain char in a Postgres string
            // EXPLAIN ANALYZE / MariaDB ANALYZE run the statement.
            ("EXPLAIN ANALYZE DELETE FROM t", PG, true),
            ("EXPLAIN (ANALYZE, BUFFERS) UPDATE t SET a = 1", PG, true),
            ("EXPLAIN ANALYZE UPDATE t SET a = 1 WHERE id = 1", PG, false),
            ("EXPLAIN DELETE FROM t", PG, false),
            ("EXPLAIN (VERBOSE) DELETE FROM t", PG, false),
            ("EXPLAIN ANALYZE SELECT 1", PG, false),
            ("EXPLAIN ANALYZE DELETE FROM t", MY, true),
            ("ANALYZE DELETE FROM t", MY, true),
            ("ANALYZE FORMAT=JSON UPDATE t SET a = 1", MY, true),
            ("ANALYZE TABLE t", MY, false),
        ] {
            assert_eq!(is_destructive(sql, d), want, "{sql}");
        }
        assert_eq!(destructive_reason("  truncate t", PG), Some("TRUNCATE"));
        assert_eq!(destructive_reason("alter table t add c int", PG), Some("ALTER"));
        assert_eq!(destructive_reason("update t set a = 1", PG), Some("UPDATE without WHERE"));
        assert_eq!(destructive_reason("DELETE FROM t", PG), Some("DELETE without WHERE"));
    }

    #[test]
    fn schema_changing() {
        for (sql, d, want) in [
            ("CREATE TABLE t (a int)", PG, true),
            ("  alter table t add c int", MY, true),
            ("DROP INDEX i", PG, true),
            ("RENAME TABLE a TO b", MY, true),
            ("TRUNCATE t", PG, true),
            ("COMMENT ON TABLE t IS 'x'", PG, true),
            ("-- c\nSELECT 1; CREATE VIEW v AS SELECT 1", PG, true),
            ("SELECT 'create table x'", PG, false),
            ("SELECT 1 -- drop table t", PG, false),
            ("INSERT INTO t VALUES (1)", PG, false),
            ("COMMENT 'x'", PG, false),
            ("EXPLAIN DROP TABLE t", PG, false),
            ("EXPLAIN ANALYZE CREATE TABLE a AS SELECT 1", PG, true),
            ("", PG, false),
        ] {
            assert_eq!(is_schema_changing(sql, d), want, "{sql}");
        }
    }

    #[test]
    fn explain_check() {
        for (sql, d, want) in [
            ("EXPLAIN SELECT 1", PG, true),
            ("explain analyze select 1", PG, true),
            ("EXPLAIN (ANALYZE, FORMAT JSON) SELECT 1", PG, true),
            ("-- c\nEXPLAIN SELECT 1", PG, true),
            ("EXPLAIN FORMAT=TREE SELECT 1", MY, true),
            ("ANALYZE t", PG, false),
            ("ANALYZE SELECT 1", MY, false),
            ("SELECT 'EXPLAIN'", PG, false),
            ("", PG, false),
            ("EXPLAIN SELECT 1", Dialect::Elastic, false),
            ("EXPLAIN SELECT 1", Dialect::Mongo, false),
        ] {
            assert_eq!(is_explain(sql, d), want, "{sql}");
        }
    }
}
