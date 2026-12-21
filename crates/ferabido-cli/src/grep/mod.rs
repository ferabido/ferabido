// SPDX-License-Identifier: MIT
//! Searching and printing for `git grep` (Documentation/git-grep.adoc,
//! Documentation/config/grep.adoc, `color.grep.<slot>` in
//! Documentation/config/color.adoc).
//!
//! The output format was taken from the `git` binary:
//!
//! - A line is `<name><sep><line number><sep><column><sep><text>`, the
//!   fields present as asked for; `<sep>` is `:` for selected lines, `-`
//!   for context lines and `=` for function lines (`-p`, `-W`). With `-z`
//!   every separator is a NUL. `--heading` prints the name on a line of its
//!   own instead.
//! - `--` separates groups of lines that are not adjacent when context is
//!   shown (`-A`, `-B`, `-C`, `-W`), also between files; `--break` prints
//!   an empty line between files instead.
//! - `-p` shows the closest line before a selected line that looks like a
//!   function header (even when the selected line looks like one itself),
//!   unless it was already shown. `-W` shows the whole function: from the
//!   header at or before the line, extended upwards over lines that are
//!   neither blank nor headers, down to the line before the next header,
//!   without trailing blank lines.
//! - A file that looks binary (a NUL in its first 8000 bytes, or the
//!   `diff` attribute unset) prints `Binary file <name> matches` instead of
//!   lines; with context it prints nothing but still counts as output for
//!   the `--` between files.
//! - Colours: every match in a shown line is coloured (`matchSelected`
//!   in selected lines, `matchContext` in context and function lines), the
//!   text around it in `selected`, `context` or `function`.
//! - A search for exactly `^$` also reports the empty "line" after the
//!   final newline of a file whose last line is not empty.

/// The patterns (moved to `ferabido_porcelain::grep::pattern`).
pub mod pattern {
    pub use ferabido_porcelain::grep::pattern::*;

    /// Whether the character type locale of this process is UTF-8.
    pub fn utf8_locale() -> bool {
        ferabido_porcelain::grep::pattern::utf8_locale(&ferabido_config::SystemEnv::default())
    }
}

use crate::color::RESET;
use crate::messages::grep as msg;
use ferabido_porcelain::grep::{Context, Found};
pub use ferabido_porcelain::grep::{FuncName, looks_binary};
use pattern::Matcher;

/// Output options.
#[derive(Debug, Default, Clone)]
pub struct Options {
    pub line_number: bool,
    pub column: bool,
    /// Not `-h`.
    pub with_filename: bool,
    pub files_with_matches: bool,
    pub files_without_match: bool,
    pub count: bool,
    pub quiet: bool,
    pub only_matching: bool,
    pub null: bool,
    pub heading: bool,
    pub file_break: bool,
    pub before: usize,
    pub after: usize,
    pub show_function: bool,
    pub function_context: bool,
    pub max_count: Option<usize>,
    /// `-a`.
    pub text: bool,
    /// `-I`.
    pub skip_binary: bool,
}

impl Options {
    /// How many selected lines a search of a file looks for: one is
    /// enough to name the file (`-l`, `-L`, `-q`), as in git, which then
    /// does not look at the rest of the file.
    #[must_use]
    pub fn search_limit(&self) -> Option<usize> {
        if self.files_with_matches || self.files_without_match || self.quiet {
            Some(1)
        } else {
            self.max_count
        }
    }
}

/// The escape sequences of the colour slots; `None` without colour.
#[derive(Debug, Default, Clone)]
pub struct Colors {
    pub filename: String,
    pub separator: String,
    pub line_number: String,
    pub column: String,
    pub function: String,
    pub match_selected: String,
    pub match_context: String,
    pub selected: String,
    pub context: String,
}

/// One file to search.
pub struct Source<'a> {
    /// The name as shown (with the revision prefix, quoted as needed).
    pub name: &'a [u8],
    pub data: &'a [u8],
    /// The `diff` attribute or `-a`/`--textconv` decided already:
    /// `Some(true)` binary, `Some(false)` text; `None` looks at the data.
    pub binary: Option<bool>,
    pub funcname: &'a FuncName,
}

/// Searches files and prints the results.
pub struct Printer {
    pub opts: Options,
    colors: Option<Colors>,
    pub out: Vec<u8>,
    /// Something was printed in line mode (for `--` and `--break`).
    shown_any: bool,
    /// The exit status is 0: a file matched (with `-L`: a file was
    /// listed).
    pub hit: bool,
    /// `-O`: the names of matching files are collected here instead of
    /// being printed.
    pub collect: Option<Vec<Vec<u8>>>,
    /// A search failed (`-P`, PCRE2 limits): git ends with this message.
    pub error: Option<String>,
}

/// The state of the file being printed in line mode.
struct FileOut<'a, 'b> {
    p: &'a mut Printer,
    m: &'a Matcher,
    src: &'a Source<'b>,
    lines: &'a [&'b [u8]],
    started: bool,
    last: Option<usize>,
}

fn seg(out: &mut Vec<u8>, color: &str, text: &[u8]) {
    if color.is_empty() {
        out.extend_from_slice(text);
    } else {
        out.extend_from_slice(color.as_bytes());
        out.extend_from_slice(text);
        out.extend_from_slice(RESET.as_bytes());
    }
}

impl Printer {
    pub fn new(opts: Options, colors: Option<Colors>) -> Printer {
        Printer {
            opts,
            colors,
            out: Vec::new(),
            shown_any: false,
            hit: false,
            collect: None,
            error: None,
        }
    }

    /// A printer with the same options and colours, nothing printed yet:
    /// a thread renders files with it ahead of the output (see
    /// [`Printer::stateless`]).
    #[must_use]
    pub fn fresh(&self) -> Printer {
        Printer::new(self.opts.clone(), self.colors.clone())
    }

    /// Whether what a file prints depends on the file alone, not on the
    /// files printed before it (`--` between files with context lines,
    /// `--break`) or collected names (`-O`): then a [`Printer::fresh`]
    /// one renders it the same.
    #[must_use]
    pub fn stateless(&self) -> bool {
        !self.context_mode() && !self.opts.file_break && self.collect.is_none()
    }

    fn context_mode(&self) -> bool {
        self.opts.before > 0 || self.opts.after > 0 || self.opts.function_context
    }

    fn colored(&mut self, slot: fn(&Colors) -> &str, text: &[u8]) {
        match &self.colors {
            Some(c) => seg(&mut self.out, slot(c), text),
            None => self.out.extend_from_slice(text),
        }
    }

    fn name(&mut self, name: &[u8]) {
        self.colored(|c| &c.filename, name);
    }

    fn sep(&mut self, sep: u8) {
        if self.opts.null {
            self.out.push(0);
        } else {
            self.colored(|c| &c.separator, &[sep]);
        }
    }

    /// Search one file.
    /// `found`: the result of the search when a thread made it already
    /// (with the same patterns, `max_count` and `after`).
    pub fn grep(&mut self, m: &Matcher, src: &Source<'_>, found: Option<Found>) {
        let binary = !self.opts.text && src.binary.unwrap_or_else(|| looks_binary(src.data));
        if binary && self.opts.skip_binary {
            return;
        }
        // A search a thread made already is not split into lines again
        // unless the lines are shown.
        let (count, error, done, pre) = match found {
            Some(f) => (f.count, f.error.clone(), None, Some(f)),
            None => {
                let s = ferabido_porcelain::grep::search(
                    m,
                    src.data,
                    self.opts.search_limit(),
                    self.opts.after,
                );
                (s.count, s.error.clone(), Some(s), None)
            }
        };
        if error.is_some() {
            self.error = error;
            return;
        }
        let without = self.opts.files_without_match;
        if self.opts.quiet {
            self.hit |= if without { count == 0 } else { count > 0 };
            return;
        }
        if without {
            if count == 0 {
                self.hit = true;
                self.name_line(src.name);
            }
            return;
        }
        if count == 0 {
            return;
        }
        self.hit = true;
        if self.opts.files_with_matches {
            self.name_line(src.name);
            return;
        }
        if self.opts.count {
            if self.opts.with_filename {
                self.name(src.name);
                self.sep(b':');
            }
            self.out.extend_from_slice(format!("{count}\n").as_bytes());
            return;
        }
        if binary {
            // With context lines the first file shown gets no message
            // (git's quirk); later ones do.
            if !self.context_mode() || self.shown_any {
                self.out.extend_from_slice(msg::BINARY_BEFORE.as_bytes());
                self.name(src.name);
                self.out.extend_from_slice(msg::BINARY_AFTER.as_bytes());
            }
            self.shown_any = true;
            return;
        }
        let found = match (done, pre) {
            (Some(s), _) => s,
            (None, Some(f)) => ferabido_porcelain::grep::search_from(src.data, f),
            (None, None) => unreachable!("one of them"),
        };
        let mut f = FileOut {
            p: self,
            m,
            src,
            lines: &found.lines,
            started: false,
            last: None,
        };
        f.run(&found.selected);
        self.error = m.take_error();
    }

    /// `-l`, `-L`: the name alone.
    fn name_line(&mut self, name: &[u8]) {
        if let Some(c) = self.collect.as_mut() {
            c.push(name.to_vec());
            return;
        }
        self.name(name);
        self.out.push(if self.opts.null { 0 } else { b'\n' });
    }
}

impl FileOut<'_, '_> {
    fn run(&mut self, selected: &[bool]) {
        let ctx = Context {
            before: self.p.opts.before,
            after: self.p.opts.after,
            show_function: self.p.opts.show_function,
            function_context: self.p.opts.function_context,
        };
        let (lines, funcname) = (self.lines, self.src.funcname);
        ferabido_porcelain::grep::shown_lines(lines, selected, &ctx, funcname, |i, kind| {
            self.line(i, kind.separator());
            self.last == Some(i)
        });
    }

    /// Separators before line `i`: between files, and between groups.
    /// `shown`: the line is printed (with `-o` context and function lines
    /// are not, but still put out the `--` that would precede them and do
    /// not count as shown for the next one).
    fn begin(&mut self, i: usize, shown: bool) {
        let ctx = self.p.context_mode();
        match self.last {
            None if self.p.shown_any && self.p.opts.file_break => self.p.out.push(b'\n'),
            None if self.p.shown_any && ctx => self.group_sep(),
            Some(l) if ctx && i > l + 1 => self.group_sep(),
            _ => {}
        }
        if shown {
            if !self.started {
                self.started = true;
                if self.p.opts.heading {
                    self.p.name(self.src.name);
                    self.p.out.push(b'\n');
                }
            }
            self.last = Some(i);
        }
        self.p.shown_any = true;
    }

    fn group_sep(&mut self) {
        self.p.colored(|c| &c.separator, b"--");
        self.p.out.push(b'\n');
    }

    fn prefix(&mut self, i: usize, sep: u8, column: Option<usize>) {
        if self.p.opts.with_filename && !self.p.opts.heading {
            self.p.name(self.src.name);
            self.p.sep(sep);
        }
        if self.p.opts.line_number {
            self.p
                .colored(|c| &c.line_number, (i + 1).to_string().as_bytes());
            self.p.sep(sep);
        }
        if let Some(col) = column {
            self.p.colored(|c| &c.column, col.to_string().as_bytes());
            self.p.sep(sep);
        }
    }

    /// Print line `i` as a selected (`:`), context (`-`) or function (`=`)
    /// line.
    fn line(&mut self, i: usize, sep: u8) {
        let text = self.lines[i];
        // With `-v` the selected lines have no matches; git then shows
        // whole lines.
        if self.p.opts.only_matching && !self.m.invert {
            if sep != b':' {
                self.begin(i, false);
                return;
            }
            let mut from = 0;
            while let Some((s, e)) = self.m.next_match(text, from) {
                if s == e {
                    break;
                }
                self.begin(i, true);
                let col = self.p.opts.column.then_some(s + 1);
                self.prefix(i, sep, col);
                self.p.colored(|c| &c.match_selected, &text[s..e]);
                self.p.out.push(b'\n');
                from = e;
            }
            return;
        }
        self.begin(i, true);
        let col = (self.p.opts.column && sep == b':').then(|| self.m.column(text));
        self.prefix(i, sep, col);
        let Some(colors) = self.p.colors.clone() else {
            self.p.out.extend_from_slice(text);
            self.p.out.push(b'\n');
            return;
        };
        let out = &mut self.p.out;
        let (line_c, match_c) = match sep {
            b':' => (&colors.selected, &colors.match_selected),
            b'=' => (&colors.function, &colors.match_context),
            _ => (&colors.context, &colors.match_context),
        };
        let mut from = 0;
        while let Some((s, e)) = self.m.next_match(text, from) {
            if s == e {
                break;
            }
            seg(out, line_c, &text[from..s]);
            seg(out, match_c, &text[s..e]);
            from = e;
        }
        seg(out, line_c, &text[from..]);
        out.push(b'\n');
    }
}

#[cfg(test)]
mod tests {
    use super::pattern::{Atom, Syntax, Token, parse};
    use super::*;

    fn run(opts: Options, pats: &[&str], data: &[u8]) -> String {
        let tokens: Vec<Token> = pats.iter().map(|p| Token::Pattern(p.to_string())).collect();
        let (e, atoms) = parse(&tokens).unwrap();
        let atoms = atoms
            .iter()
            .map(|p| Atom::new(p, Syntax::Basic, false, false, false).unwrap())
            .collect();
        let m = Matcher::new(e, atoms, false, false);
        let mut p = Printer::new(opts, None);
        let f = FuncName::Default;
        p.grep(
            &m,
            &Source {
                name: b"f",
                data,
                binary: None,
                funcname: &f,
            },
            None,
        );
        String::from_utf8(p.out).unwrap()
    }

    const FILE: &[u8] = b"a1\n\n# c1\n# c2\nfunc one\n x\n\n\ncode\n# c3\nfunc two\n y\n\n";

    #[test]
    fn function_context() {
        let opts = Options {
            line_number: true,
            with_filename: true,
            function_context: true,
            ..Default::default()
        };
        assert_eq!(
            run(opts.clone(), &["x"], FILE),
            "f-3-# c1\nf-4-# c2\nf=5=func one\nf:6: x\n"
        );
        assert_eq!(
            run(opts, &["y"], FILE),
            "f-10-# c3\nf=11=func two\nf:12: y\n"
        );
    }

    #[test]
    fn show_function() {
        let opts = Options {
            line_number: true,
            with_filename: true,
            show_function: true,
            ..Default::default()
        };
        assert_eq!(
            run(opts, &["one", "y"], FILE),
            "f=1=a1\nf:5:func one\nf=11=func two\nf:12: y\n"
        );
    }

    #[test]
    fn context_and_max_count() {
        let opts = Options {
            with_filename: true,
            before: 1,
            after: 1,
            max_count: Some(1),
            ..Default::default()
        };
        assert_eq!(
            run(
                opts,
                &["foo_mmap"],
                b"foo mmap bar\nfoo_mmap bar\nfoo_mmap bar mmap\nx\n"
            ),
            "f-foo mmap bar\nf:foo_mmap bar\nf-foo_mmap bar mmap\n"
        );
    }

    #[test]
    fn binary() {
        let opts = Options {
            with_filename: true,
            ..Default::default()
        };
        assert_eq!(
            run(opts, &["ina"], b"bin\0binary\n"),
            "Binary file f matches\n"
        );
    }
}
