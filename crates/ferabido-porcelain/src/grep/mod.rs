// SPDX-License-Identifier: MIT
//! The search of `git grep` (Documentation/git-grep.adoc), without its
//! output: which lines of a file are selected, which are shown around
//! them as context, and which files are searched.
//!
//! - [`pattern`]: the patterns (`-G`, `-E`, `-F`, `-P`, with `-i`, `-w`)
//!   and the expression combining them (`--and`, `--or`, `--not`, `(`,
//!   `)`, `--all-match`, `-v`).
//! - [`search`]: the selected lines of one file (`-m`, and git's quirks
//!   around the last line of a file).
//! - [`shown_lines`]: the selected lines with their context (`-A`, `-B`,
//!   `-p`, `-W`) in output order.
//! - [`source`]: the files to search in the index, the work tree, a tree
//!   or a plain directory.
//!
//! Behaviour checked against the `git` binary:
//!
//! - A file looks binary when its first 8000 bytes contain a NUL, unless
//!   the `diff` attribute decides ([`diff_attribute`]). Matching itself is
//!   the same for binary files; only the output differs.
//! - `-p` shows the closest line before a selected line that looks like a
//!   function header (even when the selected line looks like one itself),
//!   unless it was already shown. `-W` shows the whole function: from the
//!   header at or before the line, extended upwards over lines that are
//!   neither blank nor headers, down to the line before the next header,
//!   without trailing blank lines.
//! - A search for exactly `^$` also reports the empty "line" after the
//!   final newline of a file whose last line is not empty.
//!
//! The command line renders the result (`ferabido-cli/src/grep`); the facade
//! `ferabido` hands it out as `Repository::grep`.

pub mod pattern;
pub mod source;

use ferabido_attr::State;
use ferabido_config::ConfigSet;

use pattern::Matcher;

/// Bytes looked at to decide whether a file is binary.
const BINARY_CHECK: usize = 8000;

/// Whether `data` looks binary (a NUL in the first 8000 bytes).
#[must_use]
pub fn looks_binary(data: &[u8]) -> bool {
    data[..data.len().min(BINARY_CHECK)].contains(&0)
}

/// What the `diff` attribute `state` of a path says: whether the file is
/// binary (`-diff`: yes, `diff`: no, `diff=<driver>`:
/// `diff.<driver>.binary`; `None`: look at the content) and the diff
/// driver, if one is named.
#[must_use]
pub fn diff_attribute<'s>(
    state: &'s State,
    config: &ConfigSet,
) -> (Option<bool>, Option<&'s [u8]>) {
    match state {
        State::Unset => (Some(true), None),
        State::Set => (Some(false), None),
        State::Value(drv) => {
            let key = format!("diff.{}.binary", String::from_utf8_lossy(drv));
            (config.bool(&key).ok().flatten(), Some(drv.as_slice()))
        }
        _ => (None, None),
    }
}

/// Runs the textconv command `cmd` of a diff driver on `data` (handed
/// over as a temporary file below `tmp_dir`) for `--textconv`, started
/// from the environment `env` (a library passes
/// [`crate::Repo::child_env`]).
///
/// # Errors
/// git's message when the command cannot run or fails.
pub fn run_textconv(
    cmd: &str,
    data: &[u8],
    tmp_dir: &std::path::Path,
    env: &ferabido_config::ChildEnv,
) -> Result<Vec<u8>, String> {
    use std::io::Write;
    let failed = || crate::messages::grep::textconv_failed(cmd);
    // A file of our own: the first free number.
    let pid = std::process::id();
    let mut n = 0usize;
    let (tmp, mut file) = loop {
        let tmp = tmp_dir.join(format!("ferabido-textconv-{pid}-{n}"));
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
        {
            Ok(f) => break (tmp, f),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 10_000 => n += 1,
            Err(_) => return Err(failed()),
        }
    };
    let written = file.write_all(data);
    drop(file);
    if written.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return Err(failed());
    }
    let mut command = ferabido_ident::editor::shell_command(cmd, &[tmp.as_os_str()]);
    env.apply(&mut command);
    let out = command.stdin(std::process::Stdio::null()).output();
    let _ = std::fs::remove_file(&tmp);
    match out {
        Ok(o) if o.status.success() => Ok(o.stdout),
        _ => Err(failed()),
    }
}

/// The function name rule of the diff driver `driver` (its `funcname` /
/// `xfuncname`), the built-in rule without one.
///
/// # Errors
/// A pattern of the driver that does not compile (git's message).
pub fn funcname_of(config: &ConfigSet, driver: &[u8]) -> Result<FuncName, String> {
    let name = String::from_utf8_lossy(driver);
    match crate::diff::driver::load(config, &name) {
        Ok(d) => Ok(match d.funcname {
            Some(f) => FuncName::Custom(f),
            None => FuncName::Default,
        }),
        Err(e) => Err(e.to_string()),
    }
}

/// The arguments git's `-O<pager>` (`--open-files-in-pager`) gives the
/// pager: for `less` and `vi` a jump to the only `pattern`, then the
/// files.
#[must_use]
pub fn open_files_args(
    pager: &str,
    names: &[Vec<u8>],
    pattern: Option<&str>,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    let base = pager.rsplit('/').next().unwrap_or(pager);
    if let Some(p) = pattern {
        if base == "less" || base == "vi" {
            let star = if base == "less" { "*" } else { "" };
            args.push(format!("+/{star}{p}").into());
        }
    }
    for n in names {
        args.push(source::os_path(std::path::Path::new(""), n).into_os_string());
    }
    args
}

/// How function header lines are recognised (`-p`, `-W`).
pub enum FuncName {
    /// The built-in rule: a line starting with a letter, `_` or `$`.
    Default,
    /// The patterns of a diff driver (`diff.<driver>.funcname` /
    /// `xfuncname`, or a built-in driver).
    Custom(ferabido_diff::FuncName),
}

impl FuncName {
    /// Whether `line` is a function header.
    #[must_use]
    pub fn is_func(&self, line: &[u8]) -> bool {
        match self {
            FuncName::Default => ferabido_diff::default_funcname(line),
            FuncName::Custom(f) => f.is_func(line),
        }
    }
}

/// Split into lines without their `\n`.
fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    let ends = memchr::memchr_iter(b'\n', data);
    let mut lines = Vec::with_capacity(data.len() / 40 + 1);
    let mut start = 0;
    for end in ends {
        lines.push(&data[start..end]);
        start = end + 1;
    }
    // The text after the last newline is a line unless the file ends
    // with a newline (or is empty).
    if start < data.len() {
        lines.push(&data[start..]);
    }
    lines
}

/// The result of [`search`] for one file.
pub struct Search<'d> {
    /// The lines of the file, without their `\n` (empty when the patterns
    /// rule out the whole file; possibly with git's empty "line" after
    /// the final newline, see [`Matcher::selects_eof_line`]).
    pub lines: Vec<&'d [u8]>,
    /// Which of `lines` are selected.
    pub selected: Vec<bool>,
    /// The number of selected lines.
    pub count: usize,
    /// A search that failed (`-P` hit PCRE2's match or JIT stack limit):
    /// git ends with this message.
    pub error: Option<String>,
}

/// What [`search`] decided about a file, without the file: for a thread
/// that searched it while the output is made elsewhere
/// ([`search_from`]).
#[derive(Debug, Clone)]
pub struct Found {
    /// Which lines are selected (see [`Search::selected`]).
    pub selected: Vec<bool>,
    /// The number of selected lines.
    pub count: usize,
    /// See [`Search::error`].
    pub error: Option<String>,
}

impl Search<'_> {
    /// What was decided, without the lines.
    #[must_use]
    pub fn into_found(self) -> Found {
        Found {
            selected: self.selected,
            count: self.count,
            error: self.error,
        }
    }
}

/// The [`Search`] of `data` that was decided as `found` (by [`search`] of
/// the same data and expression).
#[must_use]
pub fn search_from(data: &[u8], found: Found) -> Search<'_> {
    let mut lines = if found.selected.is_empty() {
        Vec::new()
    } else {
        split_lines(data)
    };
    if found.selected.len() == lines.len() + 1 {
        // The empty "line" after the final newline.
        lines.push(&data[data.len()..]);
    }
    Search {
        lines,
        selected: found.selected,
        count: found.count,
        error: found.error,
    }
}

/// Select the lines of `data` the expression of `m` selects (after `-v`),
/// at most `max_count` of them. `after`: the after-context length, which
/// decides about the empty "line" after the final newline as in git.
/// With `--all-match`, nothing is selected unless every top-level term
/// matched some line.
#[must_use]
pub fn search<'d>(
    m: &Matcher,
    data: &'d [u8],
    max_count: Option<usize>,
    after: usize,
) -> Search<'d> {
    if m.looks_ahead() {
        return search_ahead(m, data, max_count, after);
    }
    let mut lines = if m.rules_out(data) {
        Vec::new()
    } else {
        split_lines(data)
    };
    let max = max_count.unwrap_or(usize::MAX);
    let mut selected = vec![false; lines.len()];
    let mut count = 0;
    let mut hits = vec![false; m.term_count()];
    for (i, l) in lines.iter().enumerate() {
        if !hits.is_empty() {
            m.term_hits(l, &mut hits);
        }
        let empty_tail = i + 1 == lines.len()
            && l.is_empty()
            && !m.selects_empty_tail(i.checked_sub(1).map(|p| selected[p]));
        if count < max && !empty_tail && m.matches(l) != m.invert {
            selected[i] = true;
            count += 1;
        }
    }
    // git looks ahead only from a line that is neither selected nor
    // after-context of a selected one.
    let looks_ahead = match selected.iter().rposition(|s| *s) {
        Some(l) => selected.len() - 1 > l + after,
        None => !selected.is_empty(),
    };
    if m.selects_eof_line() && count < max && data.ends_with(b"\n") && looks_ahead {
        lines.push(&data[data.len()..]);
        selected.push(true);
        count += 1;
    }
    if hits.iter().any(|h| !h) {
        count = 0;
        selected.iter_mut().for_each(|s| *s = false);
    }
    Search {
        lines,
        selected,
        count,
        error: m.take_error(),
    }
}

/// What [`search`] decides about `data`, without keeping the lines (a
/// line is a slice of sixteen bytes, and the files of a tree searched
/// on several threads add up): the same [`Found`] as
/// `search(..).into_found()`.
#[must_use]
pub fn search_found(m: &Matcher, data: &[u8], max_count: Option<usize>, after: usize) -> Found {
    if m.can_locate() {
        return search_located(m, data, max_count, after);
    }
    if m.looks_ahead() || m.rules_out(data) {
        return search(m, data, max_count, after).into_found();
    }
    let max = max_count.unwrap_or(usize::MAX);
    let mut selected: Vec<bool> = Vec::with_capacity(data.len() / 40 + 1);
    let mut count = 0;
    let mut hits = vec![false; m.term_count()];
    let mut start = 0;
    while start < data.len() {
        let (end, last) = match memchr::memchr(b'\n', &data[start..]) {
            Some(n) => (start + n, start + n + 1 == data.len()),
            None => (data.len(), true),
        };
        let l = &data[start..end];
        if !hits.is_empty() {
            m.term_hits(l, &mut hits);
        }
        let empty_tail = last && l.is_empty() && !m.selects_empty_tail(selected.last().copied());
        let pick = count < max && !empty_tail && m.matches(l) != m.invert;
        selected.push(pick);
        count += usize::from(pick);
        start = end + 1;
    }
    let looks_ahead = match selected.iter().rposition(|s| *s) {
        Some(l) => selected.len() - 1 > l + after,
        None => !selected.is_empty(),
    };
    if m.selects_eof_line() && count < max && data.ends_with(b"\n") && looks_ahead {
        selected.push(true);
        count += 1;
    }
    if hits.iter().any(|h| !h) {
        count = 0;
        selected.iter_mut().for_each(|s| *s = false);
    }
    Found {
        selected,
        count,
        error: m.take_error(),
    }
}

/// [`search_found`] when the selectable lines can be found by searching
/// the whole file ([`Matcher::can_locate`]): only the lines a match
/// lands in are tried, not every line (a file of many lines and few
/// matches costs one search instead of one a line). The same result.
fn search_located(m: &Matcher, data: &[u8], max_count: Option<usize>, after: usize) -> Found {
    let Some(first) = m.locate(data, 0) else {
        // No match anywhere: ruled out, as [`search`] has it.
        return Found {
            selected: Vec::new(),
            count: 0,
            error: m.take_error(),
        };
    };
    let max = max_count.unwrap_or(usize::MAX);
    let newlines = memchr::memchr_iter(b'\n', data).count();
    let lines = newlines + usize::from(!data.is_empty() && !data.ends_with(b"\n"));
    let mut selected = vec![false; lines];
    let mut count = 0;
    // `start` is the start of line `line`.
    let (mut start, mut line) = (0, 0);
    let mut next = Some(first);
    while start < data.len() && count < max {
        let Some(at) = next
            .take()
            .or_else(|| m.locate(data, start))
            .filter(|&at| at < data.len())
        else {
            break;
        };
        // The line `at` lands in (a match may start at its newline).
        let from = memchr::memrchr(b'\n', &data[start..at]).map_or(start, |i| start + i + 1);
        line += memchr::memchr_iter(b'\n', &data[start..from]).count();
        let end = memchr::memchr(b'\n', &data[at..]).map_or(data.len(), |i| at + i);
        let l = &data[from..end];
        let last = end + 1 >= data.len();
        let prev = line.checked_sub(1).map(|p| selected[p]);
        let empty_tail = last && l.is_empty() && !m.selects_empty_tail(prev);
        if !empty_tail && m.matches(l) {
            selected[line] = true;
            count += 1;
        }
        start = end + 1;
        line += 1;
    }
    let looks_ahead = match selected.iter().rposition(|s| *s) {
        Some(l) => selected.len() - 1 > l + after,
        None => !selected.is_empty(),
    };
    if m.selects_eof_line() && count < max && data.ends_with(b"\n") && looks_ahead {
        selected.push(true);
        count += 1;
    }
    Found {
        selected,
        count,
        error: m.take_error(),
    }
}

/// [`search`] for `-P` patterns. git jumps from a line that is not
/// selected (and not after-context of a selected one) to the line of the
/// earliest match in the rest of the file, matched as one text with line
/// ends matching `$`, and gives up when there is none. Lines in between
/// are never looked at, so a pattern that only matches within a line (or
/// only across lines) is selected or not as that look-ahead decides; a
/// match at the very end of the file selects the empty "line" after the
/// final newline.
fn search_ahead<'d>(
    m: &Matcher,
    data: &'d [u8],
    max_count: Option<usize>,
    after: usize,
) -> Search<'d> {
    let mut lines = split_lines(data);
    let mut starts = Vec::with_capacity(lines.len());
    let mut at = 0;
    for l in &lines {
        starts.push(at);
        at += l.len() + 1;
    }
    let n = lines.len();
    let max = max_count.unwrap_or(usize::MAX);
    let mut selected = vec![false; n];
    let mut count = 0;
    let mut last_hit: Option<usize> = None;
    let mut i = 0;
    while count < max && i < n {
        if !last_hit.is_some_and(|h| i <= h + after) {
            let Some(off) = m.look_ahead(&data[starts[i]..]) else {
                break;
            };
            let abs = starts[i] + off;
            i = if abs >= data.len() && data.ends_with(b"\n") {
                // Git for Windows has no empty "line" after the final
                // newline: a match at the end of the file is on the last
                // line.
                if cfg!(windows) { n - 1 } else { n }
            } else {
                starts.partition_point(|&s| s <= abs) - 1
            };
        }
        if i >= n {
            // The empty "line" after the final newline.
            if i == n && data.ends_with(b"\n") && m.matches(b"") {
                lines.push(&data[data.len()..]);
                selected.push(true);
                count += 1;
            }
            break;
        }
        if m.matches(lines[i]) {
            selected[i] = true;
            count += 1;
            last_hit = Some(i);
        }
        i += 1;
    }
    Search {
        lines,
        selected,
        count,
        error: m.take_error(),
    }
}

/// The context to show around selected lines.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Context {
    /// `-B`: lines before.
    pub before: usize,
    /// `-A`: lines after.
    pub after: usize,
    /// `-p`: the function header before a selected line.
    pub show_function: bool,
    /// `-W`: the whole function around a selected line.
    pub function_context: bool,
}

impl Context {
    /// Whether any context is shown (git then separates groups of lines
    /// with `--`). `-p` alone does not count.
    #[must_use]
    pub fn any(&self) -> bool {
        self.before > 0 || self.after > 0 || self.function_context
    }
}

/// What a shown line is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LineKind {
    /// A selected line (git's separator `:`).
    Selected,
    /// A context line (`-`).
    Context,
    /// A function header shown for `-p` or `-W` (`=`).
    Function,
}

impl LineKind {
    /// git's separator after the name and line number.
    #[must_use]
    pub fn separator(self) -> u8 {
        match self {
            LineKind::Selected => b':',
            LineKind::Context => b'-',
            LineKind::Function => b'=',
        }
    }
}

/// Walk the selected lines of a [`Search`] and the context `ctx` around
/// them in output order, calling `emit(index, kind)` for each line once.
/// `emit` returns whether it showed the line: a line not shown (context
/// with `-o`) does not hide the context before the next selected line.
pub fn shown_lines(
    lines: &[&[u8]],
    selected: &[bool],
    ctx: &Context,
    funcname: &FuncName,
    mut emit: impl FnMut(usize, LineKind) -> bool,
) {
    let is_func = |i: usize| funcname.is_func(lines[i]);
    let is_blank = |i: usize| lines[i].iter().all(u8::is_ascii_whitespace);
    let n = lines.len();
    let mut last: Option<usize> = None;
    let mut show = |i: usize, kind: LineKind, last: &mut Option<usize>| {
        if emit(i, kind) {
            *last = Some(i);
        }
    };
    let mut after_end: Option<usize> = None;
    let last_selected = selected.iter().rposition(|s| *s);
    for (i, &sel) in selected.iter().enumerate() {
        if sel {
            let lo = last.map_or(0, |l| l + 1);
            let mut start = i.saturating_sub(ctx.before).max(lo);
            let mut func = None;
            if ctx.function_context {
                let f = (0..=i).rev().find(|&k| is_func(k));
                let mut s0 = f.unwrap_or(0);
                if f.is_some() {
                    while s0 > 0 && !is_blank(s0 - 1) && !is_func(s0 - 1) {
                        s0 -= 1;
                    }
                }
                start = start.min(s0.max(lo));
                func = f.filter(|&f| f < i);
            }
            if ctx.show_function {
                func = (0..i).rev().find(|&k| is_func(k));
            }
            if let Some(f) = func.filter(|&f| f >= lo && f < start) {
                show(f, LineKind::Function, &mut last);
            }
            for k in start..i {
                let kind = if Some(k) == func {
                    LineKind::Function
                } else {
                    LineKind::Context
                };
                show(k, kind, &mut last);
            }
            show(i, LineKind::Selected, &mut last);
            let mut end = (i + ctx.after).min(n - 1);
            if ctx.function_context {
                let next = (i + 1..n).find(|&k| is_func(k)).unwrap_or(n);
                let mut e = next - 1;
                while e > i && is_blank(e) {
                    e -= 1;
                }
                end = end.max(e);
            }
            after_end = Some(after_end.map_or(end, |a| a.max(end)));
        } else if after_end.is_some_and(|a| i <= a) {
            show(i, LineKind::Context, &mut last);
        } else if last_selected.is_none_or(|l| i > l) {
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::pattern::{Atom, Syntax, Token, parse};
    use super::*;

    fn matcher(pats: &[&str]) -> Matcher {
        let tokens: Vec<Token> = pats.iter().map(|p| Token::Pattern(p.to_string())).collect();
        let (e, atoms) = parse(&tokens).unwrap();
        let atoms = atoms
            .iter()
            .map(|p| Atom::new(p, Syntax::Basic, false, false, false).unwrap())
            .collect();
        Matcher::new(e, atoms, false, false)
    }

    fn shown(ctx: Context, pats: &[&str], data: &[u8]) -> Vec<(usize, LineKind)> {
        let m = matcher(pats);
        let s = search(&m, data, None, ctx.after);
        let mut out = Vec::new();
        shown_lines(&s.lines, &s.selected, &ctx, &FuncName::Default, |i, k| {
            out.push((i + 1, k));
            true
        });
        out
    }

    fn perl(pat: &str) -> Matcher {
        let atom = Atom::new(pat, Syntax::Perl, false, false, false).unwrap();
        Matcher::new(
            parse(&[Token::Pattern(pat.into())]).unwrap().0,
            vec![atom],
            false,
            false,
        )
    }

    #[test]
    fn search_found_decides_as_search_does() {
        let datas: [&[u8]; 9] = [
            b"",
            b"\n",
            b"a\n",
            b"a",
            b"a\n\n",
            b"a\nb\n\nab\n",
            b"xx\n\n\nax\nb",
            b"b\nb\nb\n",
            b"\n\na",
        ];
        for pats in [
            &["a"][..],
            &["a", "b"][..],
            &["^$"][..],
            &["x*"][..],
            &["zzz"][..],
        ] {
            let m = matcher(pats);
            for data in datas {
                for max in [None, Some(1), Some(2)] {
                    for after in [0, 1, 2] {
                        let want = search(&m, data, max, after).into_found();
                        let got = search_found(&m, data, max, after);
                        assert_eq!(
                            (got.selected, got.count),
                            (want.selected, want.count),
                            "{pats:?} {data:?} {max:?} {after}"
                        );
                    }
                }
            }
        }
    }

    /// The search that only tries the lines a match lands in decides as
    /// the line by line one: anchors, `-w`, `-i`, classes that match a
    /// newline, several patterns, `--and`.
    #[test]
    fn located_search_decides_as_search_does() {
        let datas: [&[u8]; 8] = [
            b"",
            b"\n\n",
            b"ab\nb a\nxab\n",
            b"a\n\nab\nAB\n a b\n",
            b"cab\nab_\n(ab)\nab",
            b"b\na\n\nb\n",
            b"x\ny\n",
            b"\nab\n\n",
        ];
        let cases: &[(&[&str], Syntax, bool, bool)] = &[
            (&["ab"], Syntax::Fixed, false, false),
            (&["ab"], Syntax::Fixed, true, false),
            (&["ab"], Syntax::Basic, false, true),
            (&["^ab"], Syntax::Basic, false, false),
            (&["b$"], Syntax::Basic, false, false),
            (&["^$"], Syntax::Basic, false, false),
            (&["[^a]"], Syntax::Basic, false, false),
            (&["a[^x]*b"], Syntax::Basic, false, false),
            (&["a[[:space:]]*b"], Syntax::Extended, false, false),
            (&["b", "x"], Syntax::Extended, false, false),
            (&["a", "--and", "b"], Syntax::Extended, false, false),
            (&["y*"], Syntax::Extended, false, false),
        ];
        for &(pats, syn, icase, word) in cases {
            let tokens: Vec<Token> = pats
                .iter()
                .map(|p| match *p {
                    "--and" => Token::And,
                    p => Token::Pattern(p.to_string()),
                })
                .collect();
            let (e, atoms) = parse(&tokens).unwrap();
            let atoms = atoms
                .iter()
                .map(|p| Atom::new(p, syn, icase, word, false).unwrap())
                .collect();
            let m = Matcher::new(e, atoms, false, false);
            assert!(m.can_locate(), "{pats:?}");
            for data in datas {
                for max in [None, Some(1)] {
                    for after in [0, 1] {
                        let want = search(&m, data, max, after).into_found();
                        let got = search_found(&m, data, max, after);
                        assert_eq!(
                            (got.selected, got.count),
                            (want.selected, want.count),
                            "{pats:?} {syn:?} i={icase} w={word} {data:?} {max:?} {after}"
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn perl_search_reports_back_references_and_limits() {
        let m = perl(r"(\w)\1");
        assert!(m.looks_ahead());
        let data = b"abc\nxyy\nzz\nq\n";
        let s = search(&m, data, None, 0);
        assert_eq!(s.count, 2);
        assert_eq!(s.selected, [false, true, true, false]);
        assert_eq!(search(&m, data, Some(1), 0).count, 1);
        // The same decision is reachable through the hand-over type.
        let found = search(&m, data, None, 0).into_found();
        let again = search_from(data, found);
        assert_eq!((again.count, again.lines.len()), (2, 4));
    }

    #[test]
    fn perl_match_limit_is_an_error() {
        let m = perl(r"(*LIMIT_MATCH=10)(a*)*b");
        let data = format!("{}c b\n", "a".repeat(24));
        let s = search(&m, data.as_bytes(), None, 0);
        assert!(s.error.is_some_and(|e| e.contains("match limit exceeded")));
    }

    const FILE: &[u8] = b"a1\n\n# c1\n# c2\nfunc one\n x\n\n\ncode\n# c3\nfunc two\n y\n\n";

    #[test]
    fn function_context() {
        use LineKind::{Function, Selected};
        let ctx = Context {
            function_context: true,
            ..Default::default()
        };
        assert_eq!(
            shown(ctx, &["x"], FILE),
            [
                (3, LineKind::Context),
                (4, LineKind::Context),
                (5, Function),
                (6, Selected)
            ]
        );
    }

    #[test]
    fn max_count_and_eof_line() {
        let m = matcher(&["foo"]);
        let s = search(&m, b"foo\nfoo\nbar\n", Some(1), 0);
        assert_eq!(s.count, 1);
        assert_eq!(s.selected, [true, false, false]);
        let m = matcher(&["^$"]);
        let s = search(&m, b"a\n", None, 0);
        assert_eq!(s.count, usize::from(!cfg!(windows)));
    }

    #[test]
    fn binary() {
        assert!(looks_binary(b"bin\0ary"));
        assert!(!looks_binary(b"text"));
    }
}
