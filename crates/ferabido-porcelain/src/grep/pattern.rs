// SPDX-License-Identifier: MIT
//! The patterns of `git grep` and the boolean expression combining them
//! (Documentation/git-grep.adoc: `-e`, `--and`, `--or`, `--not`, `(`, `)`,
//! `-E`, `-G`, `-F`, `-P`, `-i`, `-w`).
//!
//! Behaviour checked against the `git` binary:
//!
//! - Basic and extended patterns follow POSIX: of the matches starting
//!   at the leftmost position the longest wins (`-E 'H|He'` matches `He`).
//!   They are translated into the syntax of the `regex` crate, which finds
//!   the leftmost start; a DFA run anchored there with "all matches"
//!   semantics then finds the longest end. `-P` keeps the leftmost-first
//!   semantics of Perl.
//! - Back-references of POSIX patterns run on a backtracking engine
//!   (`fancy-regex`, leftmost-longest there).
//! - `-P` is PCRE2 itself (crate `ferabido-pcre2`), compiled and run the way
//!   git does it: multi-line, JIT, and in a UTF-8 locale UTF, UCP and
//!   invalid-UTF-8 matching. One expression per line of the pattern;
//!   git's look-ahead over the rest of the file is reproduced by
//!   [`Matcher::look_ahead`]. Without a UTF-8 locale `-P` matches bytes.
//! - `-w`: a match counts only when it is neither preceded nor followed
//!   by a word character (ASCII letter, digit, `_`); otherwise the search
//!   goes on from one byte after the start of the rejected match.
//! - Adjacent expressions are combined with "or"; `--or` itself is
//!   accepted anywhere and changes nothing. `--and` binds tighter than the
//!   implicit "or", `--not` tighter than `--and`.
//! - Colouring, `-o` and `--column` look at the matches of all patterns,
//!   also those below `--not`: at each position the leftmost (then the
//!   longest) match of any pattern is taken, and an empty match ends the
//!   line.

use std::cell::RefCell;

use regex::bytes::{Regex, RegexBuilder};
use regex_automata::hybrid::dfa::{Cache, DFA};
use regex_automata::util::syntax;
use regex_automata::{Anchored, Input, MatchKind};

use crate::messages::grep as msg;

/// How patterns are written.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Syntax {
    /// `-G`, the default: POSIX basic regular expressions.
    #[default]
    Basic,
    /// `-E`: POSIX extended regular expressions.
    Extended,
    /// `-F`: fixed strings.
    Fixed,
    /// `-P`: Perl-compatible regular expressions (the syntax of the
    /// `regex` crate, else of `fancy-regex`).
    Perl,
}

impl Syntax {
    /// The value of `grep.patternType` (`default` is `None`).
    pub fn from_config(v: &str) -> Option<Option<Syntax>> {
        Some(match v.to_ascii_lowercase().as_str() {
            "default" => None,
            "basic" => Some(Syntax::Basic),
            "extended" => Some(Syntax::Extended),
            "fixed" => Some(Syntax::Fixed),
            "perl" => Some(Syntax::Perl),
            _ => return None,
        })
    }

    /// The syntax `grep.patternType` (or, when it is unset, unknown or
    /// `default`, `grep.extendedRegexp`) asks for; basic otherwise.
    #[must_use]
    pub fn configured(config: &ferabido_config::ConfigSet) -> Syntax {
        let configured = config
            .string("grep.patterntype")
            .ok()
            .flatten()
            .and_then(|v| Syntax::from_config(&v.to_string()))
            .flatten();
        configured.unwrap_or_else(|| {
            if config.bool("grep.extendedregexp").ok().flatten() == Some(true) {
                Syntax::Extended
            } else {
                Syntax::Basic
            }
        })
    }
}

/// How a pattern is matched.
enum Engine {
    /// The automata of the `regex` crate.
    Automaton {
        /// Finds the leftmost match.
        first: Regex,
        /// The same pattern with `^`/`$` matching at line ends, to rule
        /// out a whole buffer at once.
        whole: Regex,
        /// Finds the longest match at a given start (POSIX syntaxes).
        longest: Option<Box<(DFA, RefCell<Cache>)>>,
    },
    /// A backtracking engine, for `-P` look-around, atomic groups and
    /// back-references (in every syntax).
    Backtrack(fancy_regex::Regex, Required),
    /// PCRE2 itself, for every `-P` pattern: what git matches `-P`
    /// patterns with.
    Pcre(Pcre),
}

/// The PCRE2 patterns of one `-P` atom (one per line of the pattern;
/// the leftmost match of any of them, the longest at a tie).
struct Pcre {
    regs: Vec<ferabido_pcre2::Regex>,
    /// The message of the first search that failed (match limit, JIT
    /// stack limit, ...); git dies with it.
    error: RefCell<Option<String>>,
}

impl Clone for Pcre {
    fn clone(&self) -> Pcre {
        Pcre {
            regs: self.regs.clone(),
            error: RefCell::new(None),
        }
    }
}

impl Clone for Engine {
    /// Shares the compiled automata; the copy gets its own scratch
    /// space, so copies can search on other threads.
    fn clone(&self) -> Engine {
        match self {
            Engine::Automaton {
                first,
                whole,
                longest,
            } => Engine::Automaton {
                first: first.clone(),
                whole: whole.clone(),
                longest: longest.as_ref().map(|l| {
                    let cache = l.0.create_cache();
                    Box::new((l.0.clone(), RefCell::new(cache)))
                }),
            },
            Engine::Backtrack(r, q) => Engine::Backtrack(r.clone(), q.clone()),
            Engine::Pcre(p) => Engine::Pcre(p.clone()),
        }
    }
}

/// One compiled pattern.
#[derive(Clone)]
pub struct Atom {
    engine: Engine,
    word: bool,
    /// The pattern may select the empty "line" after the final newline
    /// of a file (POSIX syntaxes without `-w`).
    pub eof_line: bool,
    /// The pattern has both `^` and `$` (see
    /// [`Matcher::selects_empty_tail`]).
    anchored: bool,
}

/// Compile `text` for the backtracking engine.
fn backtracking(
    text: &str,
    icase: bool,
    utf8: bool,
    longest: bool,
) -> Result<fancy_regex::Regex, fancy_regex::Error> {
    let mut b = fancy_regex::RegexBuilder::new(text);
    b.case_insensitive(icase)
        .unicode_mode(utf8)
        .bytes_mode(if utf8 {
            fancy_regex::BytesMode::UnicodeBytes
        } else {
            fancy_regex::BytesMode::Ascii
        })
        .leftmost_longest(longest);
    b.build()
}

/// Literals every match of a backtracking pattern needs in its line: a
/// cheap test before the backtracking engine runs. Look-around is only
/// tested within the line, so a positive look-behind or look-ahead of
/// literal text is needed in the line too, adjacent to what follows or
/// precedes it.
#[derive(Clone, Debug, Default)]
pub(crate) struct Required(Vec<memchr::memmem::Finder<'static>>);

impl Pcre {
    /// The start of the earliest match of any pattern in `rest` (the
    /// whole rest of a file, line ends matching `$`): git's look-ahead
    /// for the next line that can match.
    fn look_ahead(&self, rest: &[u8]) -> Option<usize> {
        let mut best: Option<usize> = None;
        for re in &self.regs {
            match re.find_at(rest, 0, false) {
                Ok(Some((s, _))) => best = Some(best.map_or(s, |b| b.min(s))),
                Ok(None) => {}
                Err(e) => {
                    self.fail(&e);
                    return None;
                }
            }
        }
        best
    }

    fn fail(&self, e: &ferabido_pcre2::MatchError) {
        let mut slot = self.error.borrow_mut();
        if slot.is_none() {
            *slot = Some(format!(
                "pcre2_{}match failed with error code {}: {}",
                if e.jit { "jit_" } else { "" },
                e.code,
                e.message
            ));
        }
    }

    fn find(&self, line: &[u8], from: usize) -> Option<(usize, usize)> {
        // A search after a match goes on in the rest of the line, as if
        // it began there: look-behind does not see the match and `^`
        // does not match.
        let rest = &line[from..];
        let mut best: Option<(usize, usize)> = None;
        for re in &self.regs {
            match re.find_at(rest, 0, from > 0) {
                Ok(Some((s, e))) => {
                    let n = line.len();
                    let (s, e) = ((s + from).min(n), (e + from).min(n).max(s + from).min(n));
                    best = match best {
                        Some((bs, be)) if bs < s || (bs == s && be >= e) => Some((bs, be)),
                        _ => Some((s, e)),
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    self.fail(&e);
                    return None;
                }
            }
        }
        best
    }
}

impl Required {
    /// Nothing is required when the pattern cannot be analysed or the
    /// whole pattern is case-insensitive (`-i`).
    fn of(text: &str, icase: bool) -> Required {
        if icase {
            return Required::default();
        }
        let Ok(tree) = fancy_regex::Expr::parse_tree(text) else {
            return Required::default();
        };
        let mut runs = Vec::new();
        let mut cur = Vec::new();
        collect(&tree.expr, &mut cur, &mut runs);
        runs.push(cur);
        runs.retain(|r| !r.is_empty());
        runs.sort_by_key(|r| std::cmp::Reverse(r.len()));
        // Runs contained in a longer one add nothing.
        let mut kept: Vec<Vec<u8>> = Vec::new();
        for r in runs {
            if !kept.iter().any(|k| memchr::memmem::find(k, &r).is_some()) {
                kept.push(r);
            }
        }
        let mut runs = kept;
        runs.truncate(2);
        Required(
            runs.into_iter()
                .map(|r| memchr::memmem::Finder::new(&r).into_owned())
                .collect(),
        )
    }

    fn found_in(&self, hay: &[u8]) -> bool {
        self.0.iter().all(|f| f.find(hay).is_some())
    }
}

/// Appends the literal text `e` matches for certain to `cur`; what is
/// not certain ends the run (moved to `runs`).
fn collect(e: &fancy_regex::Expr, cur: &mut Vec<u8>, runs: &mut Vec<Vec<u8>>) {
    use fancy_regex::{Expr, LookAround};
    fn end(cur: &mut Vec<u8>, runs: &mut Vec<Vec<u8>>) {
        runs.push(std::mem::take(cur));
    }
    /// The text of `e` alone: `Ok` when all of it is certain, else the
    /// runs found inside.
    fn alone(e: &Expr) -> Result<Vec<u8>, Vec<Vec<u8>>> {
        let (mut cur, mut runs) = (Vec::new(), Vec::new());
        collect(e, &mut cur, &mut runs);
        if runs.is_empty() {
            Ok(cur)
        } else {
            runs.push(cur);
            Err(runs)
        }
    }
    match e {
        // Zero-width: what precedes and what follows stay adjacent.
        Expr::Empty | Expr::Assertion(_) | Expr::KeepOut => {}
        Expr::LookAround(_, LookAround::LookAheadNeg | LookAround::LookBehindNeg) => {}
        Expr::Literal { val, casei: false } if val.is_ascii() => {
            cur.extend_from_slice(val.as_bytes());
        }
        Expr::Concat(children) => {
            for c in children {
                collect(c, cur, runs);
            }
        }
        Expr::Group(c) => collect(c, cur, runs),
        Expr::AtomicGroup(c) => collect(c, cur, runs),
        Expr::Repeat { child, lo, hi, .. } if *lo >= 1 => match alone(child) {
            Ok(text) if lo == hi && *lo <= 4 => {
                for _ in 0..*lo {
                    cur.extend_from_slice(&text);
                }
            }
            // The first repetition follows what came before; nothing
            // certain follows it.
            Ok(text) => {
                cur.extend_from_slice(&text);
                end(cur, runs);
            }
            Err(inner) => {
                end(cur, runs);
                runs.extend(inner);
            }
        },
        // A look-behind ends where the match goes on: its text precedes
        // what follows.
        Expr::LookAround(c, LookAround::LookBehind) => {
            end(cur, runs);
            collect(c, cur, runs);
        }
        // A look-ahead starts where the match goes on: its text follows
        // what came before, and what follows starts at the same place.
        Expr::LookAround(c, LookAround::LookAhead) => match alone(c) {
            Ok(text) => {
                let mut ahead = cur.clone();
                ahead.extend_from_slice(&text);
                runs.push(ahead);
            }
            Err(inner) => runs.extend(inner),
        },
        _ => end(cur, runs),
    }
}

/// The message of a backtracking engine error, without its position.
fn backtrack_reason(e: &fancy_regex::Error) -> String {
    match e {
        fancy_regex::Error::ParseError(_, p) => p.to_string(),
        e => e.to_string(),
    }
}

/// Whether the character type locale of `env` is UTF-8 (`LC_ALL`, else
/// `LC_CTYPE`, else `LANG`). git's regular expressions then work on
/// characters, else on bytes.
pub fn utf8_locale(env: &dyn ferabido_config::Environment) -> bool {
    // Git for Windows' regular expressions (other than `-P`) work on bytes
    // whatever the locale variables say (see `Atom::new`).
    if cfg!(windows) {
        let _ = env;
        return false;
    }
    ["LC_ALL", "LC_CTYPE", "LANG"]
        .iter()
        .find_map(|k| env.var(k).filter(|v| !v.is_empty()))
        .is_some_and(|v| {
            let v = v.to_string_lossy().to_ascii_lowercase();
            v.contains("utf-8") || v.contains("utf8")
        })
}

/// POSIX character classes as the C library defines them in a UTF-8
/// locale (the `regex` crate's own are ASCII only). The no-break spaces
/// are not spaces there.
const UNICODE_CLASSES: [(&str, &str); 10] = [
    ("[:alpha:]", r"\p{Alphabetic}"),
    ("[:alnum:]", r"\p{Alphabetic}0-9"),
    ("[:upper:]", r"\p{Uppercase}"),
    ("[:lower:]", r"\p{Lowercase}"),
    (
        "[:punct:]",
        r"[[^\p{White_Space}\p{C}\p{Alphabetic}0-9]\u{A0}\u{2007}\u{202F}]",
    ),
    (
        "[:graph:]",
        r"[[^\p{White_Space}\p{C}]\u{A0}\u{2007}\u{202F}]",
    ),
    ("[:print:]", r"[^\p{C}]"),
    ("[:space:]", r"[\s--[\u{A0}\u{2007}\u{202F}]]"),
    ("[:blank:]", r"[\t\p{Zs}--[\u{A0}\u{2007}\u{202F}]]"),
    ("[:cntrl:]", r"\p{Cc}"),
];

/// A pattern without a character the POSIX syntaxes give a meaning to.
fn is_literal(pattern: &str) -> bool {
    !pattern.contains([
        '\\', '[', ']', '(', ')', '{', '}', '*', '+', '?', '.', '^', '$', '|',
    ])
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// A pattern with bytes that are not UTF-8 (escaped by [`ferabido_bstr`]): each
/// matches that byte. A bracket expression holding one matches nothing,
/// as with git.
fn escapes_as_bytes(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let byte = |c: char| u32::from(c) as u8;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c == '\\' && i + 1 < chars.len() {
            out.push(c);
            out.push(chars[i + 1]);
            i += 2;
        } else if c == '[' {
            let mut j = i + 1;
            if chars.get(j) == Some(&'^') {
                j += 1;
            }
            if chars.get(j) == Some(&']') {
                j += 1;
            }
            while j < chars.len() && chars[j] != ']' {
                if chars[j] == '[' && chars.get(j + 1) == Some(&':') {
                    while j + 1 < chars.len() && !(chars[j] == ':' && chars[j + 1] == ']') {
                        j += 1;
                    }
                    j += 1;
                } else if chars[j] == '\\' {
                    j += 1;
                }
                j += 1;
            }
            let end = (j + 1).min(chars.len());
            if chars[i..end].iter().any(|&c| ferabido_bstr::is_escape(c)) {
                // Such a byte is no member; a class left without members
                // matches nothing.
                let kept: String = chars[i..end]
                    .iter()
                    .filter(|&&c| !ferabido_bstr::is_escape(c))
                    .collect();
                let body = kept.trim_start_matches('[').trim_start_matches('^');
                if body == "]" || body.is_empty() {
                    out.push_str(if kept.starts_with("[^") {
                        "(?s:.)"
                    } else {
                        "[^\\s\\S]"
                    });
                } else {
                    out.push_str(&kept);
                }
            } else {
                out.extend(chars[i..end].iter());
            }
            i = end;
        } else if ferabido_bstr::is_escape(c) {
            out.push_str(&format!("(?-u:\\x{:02x})", byte(c)));
            i += 1;
        } else {
            out.push(c);
            i += 1;
        }
    }
    out
}

impl Atom {
    /// Compile `pattern`; the error is the reason git gives.
    /// `utf8`: match characters of a UTF-8 locale instead of bytes.
    pub fn new(
        pattern: &str,
        syn: Syntax,
        icase: bool,
        word: bool,
        utf8: bool,
    ) -> Result<Atom, String> {
        // Git for Windows ignores the locale: PCRE2 always works on UTF-8
        // characters, the POSIX syntaxes on bytes; only a pattern without
        // operators folds the case of non-ASCII letters (as UTF-8 text).
        let utf8 = if cfg!(windows) {
            syn == Syntax::Perl
                || (icase && !pattern.is_ascii() && (syn == Syntax::Fixed || is_literal(pattern)))
        } else {
            utf8
        };
        if syn == Syntax::Perl {
            return Atom::pcre(pattern, icase, word, utf8);
        }
        // A pattern with newlines is a list of alternatives.
        let mut pieces = Vec::new();
        let mut groups = 0;
        let mut backrefs = false;
        for piece in pattern.split('\n') {
            pieces.push(match syn {
                Syntax::Fixed => regex::escape(piece),
                Syntax::Perl => unreachable!("-P patterns are compiled by PCRE2"),
                Syntax::Basic | Syntax::Extended => {
                    // A leading `(*NO_JIT)` option is dropped here too,
                    // unless a repeat operator follows it or what is
                    // left does not compile (then the error is that of
                    // the whole pattern).
                    let extended = syn == Syntax::Extended;
                    let stripped = piece
                        .strip_prefix("(*NO_JIT)")
                        .filter(|r| !r.starts_with('*'))
                        .and_then(|r| {
                            ferabido_revwalk::walk::grep::translate_backrefs(r, extended, groups)
                                .ok()
                        });
                    let t = match stripped {
                        Some(t) => t,
                        None => ferabido_revwalk::walk::grep::translate_backrefs(
                            piece, extended, groups,
                        )
                        .map_err(str::to_string)?,
                    };
                    groups += t.groups;
                    backrefs |= t.backrefs;
                    t.text
                }
            });
        }
        let text = if pieces.len() == 1 {
            pieces.pop().unwrap_or_default()
        } else {
            pieces
                .iter()
                .map(|p| format!("(?:{p})"))
                .collect::<Vec<_>>()
                .join("|")
        };
        let mut text = text;
        if ferabido_bstr::has_escapes(&text) {
            text = escapes_as_bytes(&text);
        }
        if utf8 && syn != Syntax::Fixed {
            for (class, unicode) in UNICODE_CLASSES {
                text = text.replace(class, unicode);
            }
        }
        // Git for Windows has no phantom line after the final newline.
        let eof_line = !word && !cfg!(windows);
        let anchored = text.contains('^') && text.contains('$');
        if backrefs {
            // POSIX back-references: leftmost-longest on the backtracking
            // engine.
            let re = backtracking(&text, icase, utf8, true).map_err(|e| {
                ferabido_revwalk::walk::grep::reason(&backtrack_reason(&e)).to_string()
            })?;
            return Ok(Atom {
                engine: Engine::Backtrack(re, Required::of(&text, icase)),
                word,
                eof_line,
                anchored,
            });
        }
        let build = |multi: bool, unicode: bool| {
            RegexBuilder::new(&text)
                .case_insensitive(icase)
                .unicode(unicode)
                .multi_line(multi)
                .build()
        };
        let first = build(false, utf8)
            .map_err(|e| ferabido_revwalk::walk::grep::reason(&e.to_string()).to_string())?;
        let whole = build(true, utf8).map_err(|e| e.to_string())?;
        let longest = {
            DFA::builder()
                .syntax(
                    syntax::Config::new()
                        .case_insensitive(icase)
                        .unicode(utf8)
                        .utf8(false),
                )
                .thompson(regex_automata::nfa::thompson::Config::new().utf8(false))
                .configure(DFA::config().match_kind(MatchKind::All))
                .build(&text)
                .ok()
                .map(|dfa| {
                    let cache = dfa.create_cache();
                    Box::new((dfa, RefCell::new(cache)))
                })
        };
        Ok(Atom {
            engine: Engine::Automaton {
                first,
                whole,
                longest,
            },
            word,
            eof_line,
            anchored,
        })
    }

    /// The line of `pattern` that does not compile (git names that one
    /// in its message), the whole pattern when none alone fails.
    #[must_use]
    pub fn failing_line(pattern: &str, syn: Syntax, icase: bool, word: bool, utf8: bool) -> &str {
        pattern
            .split('\n')
            .find(|l| Atom::new(l, syn, icase, word, utf8).is_err())
            .unwrap_or(pattern)
    }

    /// A `-P` pattern: PCRE2 compiles each line of it.
    fn pcre(pattern: &str, icase: bool, word: bool, utf8: bool) -> Result<Atom, String> {
        let opts = ferabido_pcre2::Options {
            caseless: icase,
            utf: utf8,
            ucp: utf8,
            multiline: true,
            no_jit: false,
        };
        let mut regs = Vec::new();
        for piece in pattern.split('\n') {
            let re = ferabido_pcre2::Regex::new(piece.as_bytes(), opts).map_err(|e| {
                match e.jit_error {
                    // git's own wording, without the pattern prefix.
                    Some(code) => msg::pcre_jit_failed(piece, code),
                    None => e.message,
                }
            })?;
            regs.push(re);
        }
        Ok(Atom {
            engine: Engine::Pcre(Pcre {
                regs,
                error: RefCell::new(None),
            }),
            word,
            eof_line: false,
            anchored: pattern.contains('^') && pattern.contains('$'),
        })
    }

    /// The leftmost(-longest) match in `line` starting at or after `from`.
    fn raw_find(&self, line: &[u8], from: usize) -> Option<(usize, usize)> {
        match &self.engine {
            Engine::Automaton { first, longest, .. } => {
                let m = first.find_at(line, from)?;
                let (s, mut e) = (m.start(), m.end());
                if let Some(l) = longest {
                    let (dfa, cache) = &**l;
                    let input = Input::new(line).range(s..).anchored(Anchored::Yes);
                    if let Ok(Some(hm)) = dfa.try_search_fwd(&mut cache.borrow_mut(), &input) {
                        e = e.max(hm.offset());
                    }
                }
                Some((s, e))
            }
            Engine::Pcre(p) => p.find(line, from),
            // A search that gives up (too much backtracking) finds nothing.
            Engine::Backtrack(_, q) if !q.found_in(line) => None,
            Engine::Backtrack(re, _) => re
                .find_from_pos(line, from)
                .ok()
                .flatten()
                .map(|m| (m.start(), m.end())),
        }
    }

    /// The first match in `line` at or after `from`, honouring `-w`
    /// (which never accepts an empty match).
    pub fn find(&self, line: &[u8], mut from: usize) -> Option<(usize, usize)> {
        loop {
            if from > line.len() {
                return None;
            }
            let (s, e) = self.raw_find(line, from)?;
            if !self.word {
                return Some((s, e));
            }
            let before = s == 0 || !is_word(line[s - 1]);
            let after = e == line.len() || !is_word(line[e]);
            if before && after && s < e {
                return Some((s, e));
            }
            from = s + 1;
        }
    }

    /// Whether the pattern matches somewhere in the line.
    pub fn is_match(&self, line: &[u8]) -> bool {
        match &self.engine {
            Engine::Automaton { first, .. } if !self.word => first.is_match(line),
            _ => self.find(line, 0).is_some(),
        }
    }

    /// The start of the leftmost match in `buf` (a whole file, `^` and `$`
    /// matching at line ends) at or after `from`: every line from `from`
    /// on that matches (also with `-w`) holds a match starting at or
    /// before its own, so the lines before the one this lands in do not
    /// match. `None` when there is none; `Some(None)` when this pattern
    /// cannot be searched that way (the backtracking engines).
    pub fn locate(&self, buf: &[u8], from: usize) -> Option<Option<usize>> {
        match &self.engine {
            Engine::Automaton { whole, .. } => Some(whole.find_at(buf, from).map(|m| m.start())),
            _ => None,
        }
    }

    /// Whether the pattern may match some line of `buf` (no false
    /// negatives).
    pub fn may_match_buffer(&self, buf: &[u8]) -> bool {
        match &self.engine {
            Engine::Automaton { whole, .. } => whole.is_match(buf),
            // Look-around could see across lines; search line by line
            // (unless a literal every match needs is missing).
            Engine::Backtrack(_, q) => q.found_in(buf),
            // `-P` is searched by [`Atom::look_ahead`] (git's own
            // quirks included), never ruled out here.
            Engine::Pcre(_) => true,
        }
    }

    /// For `-P`: the offset of the earliest match of this pattern in
    /// `rest` (the rest of a file from the start of a line).
    pub fn look_ahead(&self, rest: &[u8]) -> Option<usize> {
        match &self.engine {
            Engine::Pcre(p) => p.look_ahead(rest),
            _ => None,
        }
    }

    /// Whether this is a `-P` pattern.
    pub fn is_pcre(&self) -> bool {
        matches!(self.engine, Engine::Pcre(_))
    }

    /// The message of a search that failed (PCRE2's match limit or JIT
    /// stack limit), once; git ends with it.
    pub fn take_error(&self) -> Option<String> {
        match &self.engine {
            Engine::Pcre(p) => p.error.borrow_mut().take(),
            _ => None,
        }
    }
}

/// A command line token of the pattern expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    /// A pattern (`-e`).
    Pattern(String),
    /// `--and`.
    And,
    /// `--or` (dropped: adjacent expressions are or-ed anyway).
    Or,
    /// `--not`.
    Not,
    /// `(`.
    Open,
    /// `)`.
    Close,
}

impl Token {
    fn shown(&self) -> &str {
        match self {
            Token::Pattern(p) => p,
            Token::And => "--and",
            Token::Or => "--or",
            Token::Not => "--not",
            Token::Open => "(",
            Token::Close => ")",
        }
    }
}

/// The pattern expression.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    /// The pattern with this index (in the order of [`parse`]).
    Atom(usize),
    /// The expression does not match.
    Not(Box<Expr>),
    /// Both match.
    And(Box<Expr>, Box<Expr>),
    /// Either matches.
    Or(Box<Expr>, Box<Expr>),
}

impl Expr {
    fn has_not(&self) -> bool {
        match self {
            Expr::Atom(_) => false,
            Expr::Not(_) => true,
            Expr::And(a, b) | Expr::Or(a, b) => a.has_not() || b.has_not(),
        }
    }

    /// The terms of the top-level "or" (for `--all-match`).
    fn or_terms(&self) -> Vec<&Expr> {
        match self {
            Expr::Or(a, b) => {
                let mut v = a.or_terms();
                v.extend(b.or_terms());
                v
            }
            e => vec![e],
        }
    }
}

struct ExprParser<'a> {
    tokens: &'a [Token],
    pos: usize,
    atoms: Vec<String>,
}

impl ExprParser<'_> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn or(&mut self) -> Result<Expr, String> {
        let left = self.and()?;
        match self.peek() {
            None | Some(Token::Close) => Ok(left),
            Some(_) => Ok(Expr::Or(Box::new(left), Box::new(self.or()?))),
        }
    }

    fn and(&mut self) -> Result<Expr, String> {
        let left = self.not()?;
        if self.peek() == Some(&Token::And) {
            self.pos += 1;
            match self.peek() {
                Some(Token::Pattern(_) | Token::Open | Token::Not) => {}
                _ => return Err(msg::AND_NOT_FOLLOWED.into()),
            }
            return Ok(Expr::And(Box::new(left), Box::new(self.and()?)));
        }
        Ok(left)
    }

    fn not(&mut self) -> Result<Expr, String> {
        if self.peek() == Some(&Token::Not) {
            self.pos += 1;
            match self.peek() {
                Some(Token::Pattern(_) | Token::Open | Token::Not) => {}
                _ => return Err(msg::NOT_NOT_FOLLOWED.into()),
            }
            return Ok(Expr::Not(Box::new(self.not()?)));
        }
        self.primary()
    }

    fn primary(&mut self) -> Result<Expr, String> {
        match self.peek().cloned() {
            Some(Token::Pattern(p)) => {
                self.pos += 1;
                self.atoms.push(p);
                Ok(Expr::Atom(self.atoms.len() - 1))
            }
            Some(Token::Open) => {
                self.pos += 1;
                let e = self.or()?;
                if self.peek() != Some(&Token::Close) {
                    return Err(msg::UNMATCHED_PAREN.into());
                }
                self.pos += 1;
                Ok(e)
            }
            Some(Token::And) => Err(msg::AND_NOT_PRECEDED.into()),
            // Only reachable right after `(`.
            None => Err(msg::UNMATCHED_PAREN.into()),
            _ => Err(msg::NOT_A_PATTERN.into()),
        }
    }
}

/// Parse the tokens into an expression and its patterns (in expression
/// order). `--or` tokens are dropped first.
pub fn parse(tokens: &[Token]) -> Result<(Expr, Vec<String>), String> {
    let tokens: Vec<Token> = tokens
        .iter()
        .filter(|t| **t != Token::Or)
        .cloned()
        .collect();
    if tokens.is_empty() {
        return Err(msg::NO_PATTERN.into());
    }
    let mut p = ExprParser {
        tokens: &tokens,
        pos: 0,
        atoms: Vec::new(),
    };
    let e = p.or()?;
    if let Some(t) = p.peek() {
        return Err(msg::incomplete_group(t.shown()));
    }
    Ok((e, p.atoms))
}

/// Whether Git for Windows selects the empty last line of a file. It does
/// not for a pattern without both `^` and `$` (not for `$`, `^` or `z*`,
/// nor with `-P`); with both it does when the line before is not selected
/// (and there is one): `^$` finds the last line of `a\n\n` but not of
/// `a\n\n\n` (the line before is empty and selected) nor of `\n`.
#[must_use]
pub fn empty_tail_selected(anchored: bool, invert: bool, prev_selected: Option<bool>) -> bool {
    anchored && (invert || prev_selected == Some(false))
}

/// Compiled patterns and their expression. A clone shares the compiled
/// patterns and can search on another thread.
#[derive(Clone)]
pub struct Matcher {
    /// The compiled patterns.
    pub atoms: Vec<Atom>,
    expr: Expr,
    /// `--all-match`: the top-level "or" terms.
    terms: Option<Vec<Expr>>,
    /// `-v`: select the lines the expression does not match.
    pub invert: bool,
    has_not: bool,
    /// Whether the empty "line" after the final newline of a file is
    /// selected when the last real line is not (see
    /// [`Matcher::selects_eof_line`]).
    eof_line: bool,
    look_ahead: bool,
}

impl Matcher {
    /// Combine the compiled patterns `atoms` (one per [`Expr::Atom`] of
    /// `expr`); `all_match`: `--all-match`; `invert`: `-v`.
    #[must_use]
    pub fn new(expr: Expr, atoms: Vec<Atom>, all_match: bool, invert: bool) -> Matcher {
        let terms = all_match.then(|| expr.or_terms().into_iter().cloned().collect());
        let has_not = expr.has_not();
        let only_or = expr.or_terms().iter().all(|t| matches!(t, Expr::Atom(_)));
        let eof_line = !invert
            && !all_match
            && only_or
            && atoms.iter().all(|a| a.eof_line)
            && atoms.iter().any(|a| a.is_match(b""));
        let look_ahead = !invert
            && !all_match
            && only_or
            && !atoms.is_empty()
            && atoms.iter().all(Atom::is_pcre);
        Matcher {
            atoms,
            expr,
            terms,
            invert,
            has_not,
            eof_line,
            look_ahead,
        }
    }

    /// Whether an empty last line of a file is selected, given whether the
    /// line before it was (`None`: there is none). Only Git for Windows
    /// (its own regex library) restricts that, see [`empty_tail_selected`].
    #[must_use]
    pub fn selects_empty_tail(&self, prev_selected: Option<bool>) -> bool {
        !cfg!(windows)
            || empty_tail_selected(
                self.atoms.iter().any(|a| a.anchored),
                self.invert,
                prev_selected,
            )
    }

    /// git searches ahead from a line that does not match for the next
    /// match in the rest of the file; with POSIX patterns (no `-w`, no
    /// `--and`/`--not`, no `-v`) one that matches an empty line then
    /// finds the empty "line" after the final newline, which is reported
    /// as one more line. Whether that can happen.
    #[must_use]
    pub fn selects_eof_line(&self) -> bool {
        self.eof_line
    }

    fn eval(&self, e: &Expr, line: &[u8]) -> bool {
        match e {
            Expr::Atom(i) => self.atoms[*i].is_match(line),
            Expr::Not(x) => !self.eval(x, line),
            Expr::And(a, b) => self.eval(a, line) && self.eval(b, line),
            Expr::Or(a, b) => self.eval(a, line) || self.eval(b, line),
        }
    }

    /// Whether the expression matches `line` (before `-v`).
    pub fn matches(&self, line: &[u8]) -> bool {
        self.eval(&self.expr, line)
    }

    /// With `--all-match`, which top-level terms match `line`.
    pub fn term_hits(&self, line: &[u8], hits: &mut [bool]) {
        if let Some(terms) = &self.terms {
            for (t, h) in terms.iter().zip(hits.iter_mut()) {
                if !*h && self.eval(t, line) {
                    *h = true;
                }
            }
        }
    }

    /// The number of `--all-match` terms (0 without the option).
    pub fn term_count(&self) -> usize {
        self.terms.as_ref().map_or(0, Vec::len)
    }

    /// Whether no line of `buf` can be selected: no pattern matches it
    /// anywhere and the expression only selects lines with matches.
    pub fn rules_out(&self, buf: &[u8]) -> bool {
        !self.invert && !self.has_not && !self.atoms.iter().any(|a| a.may_match_buffer(buf))
    }

    /// Whether the lines that can be selected can be found with
    /// [`Matcher::locate`] instead of trying every line: only lines with
    /// a match are selected (no `-v`, `--not`, `--all-match`, nor git's
    /// look-ahead) and every pattern runs on the `regex` automata.
    #[must_use]
    pub fn can_locate(&self) -> bool {
        !self.invert
            && !self.has_not
            && self.terms.is_none()
            && !self.look_ahead
            && self
                .atoms
                .iter()
                .all(|a| matches!(a.engine, Engine::Automaton { .. }))
    }

    /// With [`Matcher::can_locate`]: the earliest start of a match of any
    /// pattern in `buf` at or after `from` (see [`Atom::locate`]): no line
    /// before the one it lands in, from `from` on, can be selected.
    pub fn locate(&self, buf: &[u8], from: usize) -> Option<usize> {
        self.atoms
            .iter()
            .filter_map(|a| a.locate(buf, from).flatten())
            .min()
    }

    /// Whether git looks ahead for the next line that can match in the
    /// rest of the file (`-P` patterns only, in plain `-e` lists without
    /// `--and`, `--not`, `-v` or `--all-match`; see
    /// [`Matcher::look_ahead`]).
    #[must_use]
    pub fn looks_ahead(&self) -> bool {
        self.look_ahead
    }

    /// The offset in `rest` (the file from the start of a line) of the
    /// earliest match of any pattern.
    pub fn look_ahead(&self, rest: &[u8]) -> Option<usize> {
        self.atoms.iter().filter_map(|a| a.look_ahead(rest)).min()
    }

    /// The message of a search that failed (a `-P` pattern that hit
    /// PCRE2's match or JIT stack limit), if one did since the last call;
    /// git ends with it.
    pub fn take_error(&self) -> Option<String> {
        self.atoms.iter().find_map(Atom::take_error)
    }

    /// The next match of any pattern at or after `from`: leftmost, then
    /// longest. An empty match is returned as such (callers stop there).
    pub fn next_match(&self, line: &[u8], from: usize) -> Option<(usize, usize)> {
        let mut best: Option<(usize, usize)> = None;
        for a in &self.atoms {
            if let Some((s, e)) = a.find(line, from) {
                best = match best {
                    Some((bs, be)) if bs < s || (bs == s && be >= e) => Some((bs, be)),
                    _ => Some((s, e)),
                };
            }
        }
        best
    }

    /// `--column`: one plus the offset of the first match of any pattern,
    /// 1 when there is none.
    pub fn column(&self, line: &[u8]) -> usize {
        self.atoms
            .iter()
            .filter_map(|a| a.find(line, 0).map(|m| m.0))
            .min()
            .map_or(1, |s| s + 1)
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn required_literals() {
        let req = |p: &str| -> Vec<String> {
            let mut v: Vec<String> = super::Required::of(p, false)
                .0
                .iter()
                .map(|f| String::from_utf8_lossy(f.needle()).into_owned())
                .collect();
            v.sort();
            v
        };
        assert_eq!(req("(?<=a)b"), ["ab"]);
        assert_eq!(req("(?<=static )int"), ["static int"]);
        assert_eq!(req("(?<!un)signed long"), ["signed long"]);
        assert_eq!(req(r"foo(?=\()"), ["foo("]);
        assert_eq!(req("(?<=a\\w+b)c"), ["a", "bc"]);
        assert_eq!(req("(?:ab){2}c"), ["ababc"]);
        assert_eq!(req("(?:a(?=x)b){2}"), ["ab", "ax"]);
        assert_eq!(req("(?:x|y)z"), ["z"]);
        assert!(req("(?i)abc").is_empty());
        assert!(super::Required::of("abc", true).0.is_empty());
    }

    use super::*;

    fn tokens(s: &[&str]) -> Vec<Token> {
        s.iter()
            .map(|t| match *t {
                "--and" => Token::And,
                "--or" => Token::Or,
                "--not" => Token::Not,
                "(" => Token::Open,
                ")" => Token::Close,
                p => Token::Pattern(p.to_string()),
            })
            .collect()
    }

    fn matcher(s: &[&str], syn: Syntax) -> Matcher {
        let (e, pats) = parse(&tokens(s)).unwrap();
        let atoms = pats
            .iter()
            .map(|p| Atom::new(p, syn, false, false, false).unwrap())
            .collect();
        Matcher::new(e, atoms, false, false)
    }

    #[test]
    fn longest_match() {
        let m = matcher(&["H|He"], Syntax::Extended);
        assert_eq!(m.next_match(b"Hello", 0), Some((0, 2)));
        let m = matcher(&["He", "Hel"], Syntax::Basic);
        assert_eq!(m.next_match(b"Hello", 0), Some((0, 3)));
        let m = matcher(&["H|He"], Syntax::Perl);
        assert_eq!(m.next_match(b"Hello", 0), Some((0, 1)));
    }

    #[test]
    fn word_retry() {
        let a = Atom::new("x xx* x", Syntax::Basic, false, true, false).unwrap();
        assert_eq!(a.find(b"x x xx x", 0), Some((2, 8)));
        let a = Atom::new("mmap", Syntax::Basic, false, true, false).unwrap();
        assert_eq!(a.find(b"foo_mmap bar mmap", 0), Some((13, 17)));
        let a = Atom::new("foo|foo-bar", Syntax::Extended, false, true, false).unwrap();
        assert_eq!(a.find(b"foo-bar_x", 0), None);
    }

    #[test]
    fn expressions() {
        let m = matcher(&["foo mmap", "--and", "--not", "bar_mmap"], Syntax::Basic);
        assert!(m.matches(b"foo mmap bar"));
        assert!(!m.matches(b"foo mmap bar_mmap"));
        let m = matcher(
            &["(", "foo_", "--or", "baz", ")", "--and", " mmap"],
            Syntax::Basic,
        );
        assert!(m.matches(b"foo_mmap bar mmap"));
        assert!(!m.matches(b"foo mmap bar"));
        let m = matcher(&["A", "--not", "--or", "B"], Syntax::Basic);
        assert!(m.matches(b"x"));
        assert!(!m.matches(b"B"));
    }

    #[test]
    fn expression_errors() {
        let err = |s: &[&str]| parse(&tokens(s)).unwrap_err();
        assert_eq!(err(&["A", "--and"]), msg::AND_NOT_FOLLOWED);
        assert_eq!(err(&["--and", "A"]), msg::AND_NOT_PRECEDED);
        assert_eq!(err(&["("]), msg::UNMATCHED_PAREN);
        assert_eq!(err(&["A", ")"]), msg::incomplete_group(")"));
        assert_eq!(err(&["--not"]), msg::NOT_NOT_FOLLOWED);
        assert_eq!(err(&[]), msg::NO_PATTERN);
        assert!(parse(&tokens(&["A", "--or"])).is_ok());
    }

    #[test]
    fn column_and_empty() {
        let m = matcher(&["bar", "mmap"], Syntax::Basic);
        assert_eq!(m.column(b"foo mmap bar"), 5);
        let m = matcher(&["l*"], Syntax::Basic);
        assert_eq!(m.next_match(b"Hello", 0), Some((0, 0)));
        assert_eq!(m.column(b"Hello"), 1);
    }

    #[test]
    fn backreferences() {
        let find = |p: &str, syn: Syntax, line: &[u8]| {
            Atom::new(p, syn, false, false, false)
                .unwrap()
                .find(line, 0)
        };
        assert_eq!(find(r"\(a\)\1", Syntax::Basic, b"xaa"), Some((1, 3)));
        assert_eq!(find("(a*)\\1", Syntax::Extended, b"aaaa"), Some((0, 4)));
        assert_eq!(
            find("(ab|a)(b*)\\1", Syntax::Extended, b"abab"),
            Some((0, 4))
        );
        assert_eq!(find(r"\(z\)\1*", Syntax::Basic, b"zzz"), Some((0, 3)));
        assert_eq!(find("(a)\\10", Syntax::Extended, b"aa0"), Some((0, 3)));
        let err = |p: &str, syn: Syntax| Atom::new(p, syn, false, false, false).err();
        // The reason is worded as the platform's C library words it.
        let reason = if cfg!(target_os = "macos") {
            "invalid backreference number"
        } else {
            "Invalid back reference"
        };
        assert_eq!(err(r"\(a\)\2", Syntax::Basic).as_deref(), Some(reason));
        assert_eq!(err(r"\(a\1\)", Syntax::Basic).as_deref(), Some(reason));
        assert!(err("(a)\\1", Syntax::Fixed).is_none());
    }

    #[test]
    fn perl_backtracking() {
        let find = |p: &str, line: &[u8]| {
            Atom::new(p, Syntax::Perl, false, false, false)
                .unwrap()
                .find(line, 0)
        };
        assert_eq!(find("(?<=a)b", b"abc"), Some((1, 2)));
        assert_eq!(find("a(?!c)", b"acab"), Some((2, 3)));
        assert_eq!(find(r"\Qo(b\E", b"foo(bar)"), Some((2, 5)));
        assert_eq!(find(r"(*NO_JIT)(l)\1", b"hello"), Some((2, 4)));
        // Without a UTF-8 locale `.` is one byte (Git for Windows always
        // works on characters here).
        let dot_end = if cfg!(windows) { 3 } else { 2 };
        assert_eq!(find("l.", "ló".as_bytes()), Some((0, dot_end)));
        assert!(Atom::new("(*BOGUS)a", Syntax::Perl, false, false, false).is_err());
    }

    #[test]
    fn no_jit_prefix_in_posix_syntaxes() {
        for syn in [Syntax::Basic, Syntax::Extended] {
            let a = Atom::new("(*NO_JIT)var", syn, false, false, true).unwrap();
            assert_eq!(a.find(b"xvar", 0), Some((1, 4)));
        }
        let a = Atom::new("(*NO_JIT)*var", Syntax::Basic, false, false, true).unwrap();
        assert_eq!(a.find(b"xvar", 0), None);
        assert!(Atom::new("(*NO_JIT)(var", Syntax::Extended, false, false, true).is_err());
    }

    #[test]
    fn empty_tail_of_git_for_windows() {
        // `^$` on `a\n\n`: the line before is not selected.
        assert!(empty_tail_selected(true, false, Some(false)));
        // `a\n\n\n`, or a file of one empty line: not selected.
        assert!(!empty_tail_selected(true, false, Some(true)));
        assert!(!empty_tail_selected(true, false, None));
        // Without both anchors never.
        assert!(!empty_tail_selected(false, false, Some(false)));
    }

    #[test]
    fn eof_line_and_word() {
        // Git for Windows (its own regex library) does not search ahead
        // into the empty "line" after the final newline.
        assert_eq!(
            matcher(&["^x*$"], Syntax::Basic).selects_eof_line(),
            !cfg!(windows)
        );
        assert!(!matcher(&["^x*$"], Syntax::Perl).selects_eof_line());
        assert!(!matcher(&["a"], Syntax::Basic).selects_eof_line());
        assert!(!matcher(&["^$", "--and", "a"], Syntax::Basic).selects_eof_line());
        let a = Atom::new("x*", Syntax::Basic, false, true, false).unwrap();
        assert_eq!(a.find(b"", 0), None);
    }
}
