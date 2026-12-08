//! A token scan of JSON-like text up to the cursor, shared by the MongoDB (`mongosh` literals) and
//! Elasticsearch (request body) completion: strings, comments and regexes are skipped, and the
//! brackets open at the cursor are a stack of [`Frame`]s that knows whether a key or a value goes
//! there and under which key the object sits.

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum T {
    Word,
    /// `s..e` is the text between the quotes.
    Str,
    Punct,
    /// Numbers, regexes, `"""…"""`.
    Other,
}

#[derive(Clone, Copy, Debug)]
pub struct Tok {
    pub t: T,
    pub s: usize,
    pub e: usize,
}

#[derive(Debug, PartialEq, Eq)]
pub enum End {
    Code,
    /// Inside a string whose text starts at the offset, opened with that quote.
    Str(usize, char),
    /// Inside a line comment that starts at the offset.
    Line(usize),
    /// Inside a block comment, a regex or a `"""` string.
    Text,
}

#[derive(Clone, Copy)]
pub enum Syntax {
    /// `mongosh`: `'…'` / `` `…` `` strings, `//` and `/* */` comments, regexes.
    Js,
    /// Kibana console body: `"…"` and `"""…"""` strings, `#` and `//` comment lines.
    Console,
}

pub fn lex(src: &str, syn: Syntax) -> (Vec<Tok>, End) {
    let b = src.as_bytes();
    let js = matches!(syn, Syntax::Js);
    let (mut i, mut toks) = (0, Vec::<Tok>::new());
    let line_start = |i: usize| src[..i].rsplit('\n').next().is_none_or(|l| l.trim().is_empty());
    while i < b.len() {
        let c = b[i];
        let comment = match c {
            b'/' if b.get(i + 1) == Some(&b'/') => js || line_start(i),
            b'#' => !js && line_start(i),
            _ => false,
        };
        if comment {
            match src[i..].find('\n') {
                Some(n) => i += n,
                None => return (toks, End::Line(i)),
            }
            continue;
        }
        match c {
            _ if c.is_ascii_whitespace() => i += 1,
            b'/' if js && b.get(i + 1) == Some(&b'*') => match src[i + 2..].find("*/") {
                Some(n) => i += n + 4,
                None => return (toks, End::Text),
            },
            // A regex where a value starts (after `(`, `,`, `:`, `[` or nothing).
            b'/' if js && toks.last().is_none_or(|t| t.t == T::Punct && b"(,:[!&|?{".contains(&b[t.s])) => {
                let (mut j, mut class) = (i + 1, false);
                loop {
                    match b.get(j) {
                        None | Some(b'\n') => return (toks, End::Text),
                        Some(b'\\') => j += 2,
                        Some(b'[') => (class, j) = (true, j + 1),
                        Some(b']') => (class, j) = (false, j + 1),
                        Some(b'/') if !class => break,
                        _ => j += 1,
                    }
                }
                j += 1 + b[j + 1..].iter().take_while(|c| c.is_ascii_alphabetic()).count();
                toks.push(Tok { t: T::Other, s: i, e: j });
                i = j;
            }
            b'"' if !js && src[i..].starts_with("\"\"\"") => match src[i + 3..].find("\"\"\"") {
                Some(n) => {
                    toks.push(Tok { t: T::Other, s: i, e: i + n + 6 });
                    i += n + 6;
                }
                None => return (toks, End::Text),
            },
            b'"' | b'\'' | b'`' if c == b'"' || js => {
                let mut j = i + 1;
                loop {
                    match b.get(j) {
                        None => return (toks, End::Str(i + 1, c as char)),
                        Some(b'\\') => j += 2,
                        Some(&q) if q == c => break,
                        // A line break ends an unclosed `"` / `'` string (a typo, not a string to the end).
                        Some(b'\n') if c != b'`' => return (toks, End::Text),
                        _ => j += 1,
                    }
                }
                toks.push(Tok { t: T::Str, s: i + 1, e: j });
                i = j + 1;
            }
            _ if c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c >= 0x80 => {
                let e = i + b[i..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'_' || **c == b'$' || **c >= 0x80).count();
                toks.push(Tok { t: T::Word, s: i, e });
                i = e;
            }
            _ if c.is_ascii_digit() || c == b'-' && b.get(i + 1).is_some_and(u8::is_ascii_digit) => {
                let e = i + 1 + b[i + 1..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == b'.').count();
                toks.push(Tok { t: T::Other, s: i, e });
                i = e;
            }
            _ => {
                toks.push(Tok { t: T::Punct, s: i, e: i + 1 });
                i += 1;
            }
        }
    }
    (toks, End::Code)
}

/// The word being completed at the end of `src`: an open string's text, or a word that touches
/// the end. `None`: right after a literal (nothing to complete there).
pub struct Word<'a> {
    pub text: &'a str,
    /// Byte offset in `src`.
    pub at: usize,
    /// The quote of an open string.
    pub quote: Option<char>,
}

/// Splits the word being typed off the tokens. `None` inside a comment or right after a literal.
pub fn word<'a>(src: &'a str, toks: &mut Vec<Tok>, end: &End) -> Option<Word<'a>> {
    match *end {
        End::Str(at, q) => Some(Word { text: &src[at..], at, quote: Some(q) }),
        End::Line(_) | End::Text => None,
        End::Code => match toks.last() {
            Some(t) if t.t == T::Word && t.e == src.len() => {
                let t = toks.pop()?;
                Some(Word { text: &src[t.s..t.e], at: t.s, quote: None })
            }
            Some(t) if matches!(t.t, T::Str | T::Other) && t.e + usize::from(t.t == T::Str) == src.len() => None,
            _ => Some(Word { text: "", at: src.len(), quote: None }),
        },
    }
}

/// One open bracket.
#[derive(Clone, Debug, Default)]
pub struct Frame {
    pub open: u8,
    /// The key this `{` / `[` is the value of (an array's elements share it); for `(` the
    /// method called.
    pub key: Option<String>,
    /// `{`: the key just written (its value comes after `:`).
    pub last_key: Option<String>,
    /// `{`: a key goes here (after `{` or `,`, before `:`).
    pub key_pos: bool,
    /// `(` / `[`: index of the element the cursor is in.
    pub arg: usize,
    /// `(`: the first argument when it is a string (`getCollection("name")`).
    pub first_str: Option<String>,
}

/// Brackets open at the end of `toks`; tokens outside any bracket go to `top` (with closed
/// top-level calls as one `(` token each).
pub struct Walk {
    pub stack: Vec<Frame>,
    pub top: Vec<Tok>,
    /// Closed top-level calls in order: the method and its string first argument.
    pub calls: Vec<(String, Option<String>)>,
}

pub fn walk(src: &str, toks: &[Tok]) -> Walk {
    let mut w = Walk { stack: vec![], top: vec![], calls: vec![] };
    for (n, t) in toks.iter().enumerate() {
        let text = &src[t.s..t.e];
        let ch = if t.t == T::Punct { src.as_bytes()[t.s] } else { 0 };
        let parent_key = |stack: &[Frame]| match stack.last() {
            Some(f) if f.open == b'{' => f.last_key.clone().filter(|_| !f.key_pos),
            Some(f) if f.open == b'[' => f.key.clone(),
            _ => None,
        };
        match ch {
            b'{' | b'[' => {
                let key = parent_key(&w.stack);
                w.stack.push(Frame { open: ch, key, key_pos: ch == b'{', ..Default::default() });
            }
            b'(' => {
                let method = n.checked_sub(1).map(|p| toks[p]).filter(|p| p.t == T::Word).map(|p| src[p.s..p.e].to_string());
                if w.stack.is_empty() {
                    w.top.push(*t);
                }
                w.stack.push(Frame { open: b'(', key: method, ..Default::default() });
            }
            b'}' | b']' | b')' => {
                if let Some(f) = w.stack.pop()
                    && f.open == b'('
                    && w.stack.is_empty()
                {
                    w.calls.push((f.key.unwrap_or_default(), f.first_str));
                }
            }
            b':' => {
                if let Some(f) = w.stack.last_mut().filter(|f| f.open == b'{') {
                    f.key_pos = false;
                }
            }
            b',' => match w.stack.last_mut() {
                Some(f) if f.open == b'{' => (f.key_pos, f.last_key) = (true, None),
                Some(f) => f.arg += 1,
                None => w.top.push(*t),
            },
            _ => match w.stack.last_mut() {
                None => w.top.push(*t),
                Some(f) if f.open == b'{' && f.key_pos && matches!(t.t, T::Str | T::Word) => f.last_key = Some(text.to_string()),
                Some(f) if f.open == b'(' && f.arg == 0 && t.t == T::Str && f.first_str.is_none() => f.first_str = Some(text.to_string()),
                _ => {}
            },
        }
    }
    w
}

/// A plain JavaScript identifier (no quotes needed as a key or after `db.`).
pub fn js_ident(s: &str) -> bool {
    !s.is_empty() && !s.starts_with(|c: char| c.is_ascii_digit()) && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

/// `insert` for a name at a key or string position: inside an open string the name and the
/// closing quote (unless the text after the cursor already closes it); a bare word in `quote`s
/// when `bare` says it can't stand alone.
pub fn quoted(name: &str, open: Option<char>, closed: bool, bare_ok: bool) -> String {
    match open {
        Some(_) if closed => name.to_string(),
        Some(q) => format!("{name}{q}"),
        None if bare_ok => name.to_string(),
        None => format!("\"{name}\""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    type Shown = (char, Option<String>, Option<String>, bool, usize);

    fn stack(src: &str, syn: Syntax) -> Vec<Shown> {
        let (mut toks, end) = lex(src, syn);
        word(src, &mut toks, &end).unwrap();
        walk(src, &toks).stack.into_iter().map(|f| (f.open as char, f.key, f.last_key, f.key_pos, f.arg)).collect()
    }

    #[test]
    fn frames_know_keys_and_positions() {
        let s = stack(r#"{"query": {"match": {"#, Syntax::Console);
        assert_eq!(s.iter().map(|f| (f.0, f.1.as_deref(), f.3)).collect::<Vec<_>>(), [('{', None, false), ('{', Some("query"), false), ('{', Some("match"), true)]);
        let s = stack(r#"{"sort": [{"a": 1}, "#, Syntax::Console);
        assert_eq!((s[1].0, s[1].1.as_deref(), s[1].4), ('[', Some("sort"), 1));
        // After `:` a value goes there; the key is remembered.
        let s = stack(r#"{"field": "#, Syntax::Console);
        assert_eq!((s[0].2.as_deref(), s[0].3), (Some("field"), false));
        let s = stack("find({ a: 1, b", Syntax::Js);
        assert_eq!(s.iter().map(|f| (f.0, f.1.as_deref(), f.3)).collect::<Vec<_>>(), [('(', Some("find"), false), ('{', None, true)]);
    }

    #[test]
    fn strings_comments_and_regexes() {
        let (_, end) = lex(r#"{"a": "x"#, Syntax::Console);
        assert_eq!(end, End::Str(7, '"'));
        let (_, end) = lex("find({ a: 'x", Syntax::Js);
        assert_eq!(end, End::Str(11, '\''));
        assert_eq!(lex("find({ a: /x, y", Syntax::Js).1, End::Text);
        let (t, end) = lex("find({ a: /[/]x/i, b", Syntax::Js);
        assert_eq!((end, t.last().map(|t| t.t)), (End::Code, Some(T::Word)));
        assert_eq!(lex("find() // note", Syntax::Js).1, End::Line(7));
        assert_eq!(lex("{\n# note", Syntax::Console).1, End::Line(2));
        // `#` inside a line is not a comment in the console body.
        assert_eq!(lex(r##"{"a": "#x"##, Syntax::Console).1, End::Str(7, '"'));
        assert_eq!(lex("{\"a\": \"\"\"text", Syntax::Console).1, End::Text);
        assert_eq!(lex("find({ a: 'x\n", Syntax::Js).1, End::Text);
    }

    #[test]
    fn top_level_calls() {
        let src = "db.getCollection(\"a-b\").find({x: 1}).so";
        let (mut toks, end) = lex(src, Syntax::Js);
        let w = word(src, &mut toks, &end).unwrap();
        assert_eq!(w.text, "so");
        let walk = walk(src, &toks);
        assert!(walk.stack.is_empty());
        assert_eq!(walk.calls, [("getCollection".to_string(), Some("a-b".to_string())), ("find".to_string(), None)]);
    }
}
