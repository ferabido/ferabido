// SPDX-License-Identifier: MIT
//! Differential tests of `ferabido grep` against the reference git: output,
//! colours and exit codes for the work tree, the index, trees, untracked
//! files and `--no-index`. Every case runs in a temporary fixture
//! (ferabido-difftest), so nothing outside it is touched.

use ferabido_difftest::Fixture;

const HELLO_C: &str = "#include <assert.h>\n#include <stdio.h>\n\nint main(int argc, const char **argv)\n{\n\tprintf(\"Hello world.\\n\");\n\treturn 0;\n\t/* char ?? */\n}\n\n";

const HELLO_PS1: &str = "# No-op.\nfunction dummy() {}\n\n# Say hello.\nfunction hello() {\n  echo \"Hello world.\"\n  echo \"Hello again.\"\n} # hello\n\n# Still a no-op.\nfunction dummy() {}\n";

/// Function headers for `-p`/`-W`: `func` lines and other lines starting
/// with a letter, comments, blank lines.
const FUNCS: &str = "a1\n\n# c1\n# c2\nfunc one\n x\n\n\ncode\n# c3\nfunc two\n y\n\n";

fn fixture() -> Fixture {
    Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q", "-b", "main"])
        .write("hello.c", HELLO_C)
        .write(
            "file",
            "foo mmap bar\nfoo_mmap bar\nfoo_mmap bar mmap\nfoo mmap bar_mmap\nfoo_mmap bar mmap baz\n",
        )
        .write("hello_world", "Hello world\nHeLLo world\nHello_world\nHeLLo_world\n")
        .write("ab", "a+b*c\na+bc\nabc\n")
        .write("d0", "d\n0\n")
        .write("v", "vvv\n")
        .write("x", "x x xx x\n")
        .write("y", "y yy\n")
        .write("z", "zzz\n")
        .write("t/t", "test\n")
        .write("t/v", "vvv\n")
        .write("t/a/v", "vvv\n")
        .write(
            "space",
            "line without leading space1\n\tline with leading space1\n\tline with leading space2\n\tline with leading space3\nline without leading space2\n",
        )
        .write("hello.ps1", HELLO_PS1)
        .write("funcs", FUNCS)
        .write("invalid-utf8", b"\x80\nASCII\n")
        .write("\"unusual\" pathname", "unusual\n")
        .write("t/nested \"unusual\" pathname", "unusual\n")
        .write("bin", b"binary\0file\0m[*]c\0*\xc3\xa6\0\xc3\xb0\n")
        .write("double-dash", "--\n->\nother\n")
        .write(".gitignore", "*.log\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "initial"])
        .write("untracked.txt", "untr here\n")
        .write("ignored.log", "untr ignored\n")
        .write("attrs", "hello.c diff=custom\n")
        .write("attrs-binary", "hello_world -diff\nbin diff\n")
        .write("attrs-textconv", "bin diff=foo\n")
        .write_executable("q.sh", "#!/bin/sh\ntr '\\000' Q <\"$1\"\n")
}

/// Runs `grep <args>` (with `pre` before the command) in `dir` with both
/// binaries and compares stdout, stderr and the exit code.
fn each(dir: &str, pre: &[&str], cases: &[&[&str]]) {
    let mut fx = fixture();
    for args in cases {
        let mut argv: Vec<&str> = pre.to_vec();
        argv.push("grep");
        argv.extend_from_slice(args);
        fx.compare(&argv).in_dir(dir).output_only().run();
    }
}

#[test]
fn words_columns_and_expressions() {
    each(
        ".",
        &[],
        &[
            &["-n", "-w", "-e", "mmap"],
            &["-n", "-w", "-e", "mmap", "HEAD"],
            &["--column", "-w", "-e", "mmap"],
            &["--column", "-w", "-e", "mmap$", "--or", "-e", "baz"],
            &[
                "--column",
                "--invert-match",
                "-w",
                "-e",
                "baz",
                "--",
                "file",
            ],
            &[
                "--column",
                "-v",
                "-e",
                "ll",
                "--or",
                "--not",
                "-e",
                "_",
                "--",
                "hello_world",
            ],
            &[
                "--column", "-v", "--not", "-e", "_", "--and", "--not", "-e", "ll",
            ],
            &[
                "--column", "--not", "(", "--not", "-e", "foo", "--or", "--not", "-e", "baz", ")",
            ],
            &["--column", "-w", "-C1", "-e", "mmap"],
            &["-n", "--column", "-w", "-e", "bar", "-e", "mmap"],
            &["-n", "-w", "-e", "x xx* x"],
            &["-n", "-w", "-e", "^y y"],
            &["--column", "-n", "-o", "-e", "mmap"],
            &["-e", "foo mmap", "--and", "-e", "bar_mmap"],
            &[
                "(", "-e", "foo_", "--or", "-e", "baz", ")", "--and", "-e", " mmap",
            ],
            &["-e", "foo mmap", "--and", "--not", "-e", "bar_mmap"],
            &["-e", "A", "--not", "--or", "-e", "B", "--", "ab"],
            &["--all-match", "-e", "foo", "-e", "baz"],
            &["--all-match", "-e", "foo", "-e", "nothing"],
            &["-o", "-e", "He", "-e", "Hel", "hello_world"],
            &["-o", "-E", "-e", "H|He", "hello_world"],
            &["-o", "o\\|l*", "hello_world"],
            &["--column", "-e", "l*", "-e", "o", "hello_world"],
        ],
    );
}

#[test]
fn pattern_types_and_errors() {
    each(
        ".",
        &["-c", "grep.extendedRegexp=true"],
        &[&["a+b*c", "ab"]],
    );
    each(
        ".",
        &["-c", "grep.patternType=fixed"],
        &[&["a+b*c", "ab"], &["-G", "a+b", "ab"]],
    );
    each(
        ".",
        &[
            "-c",
            "grep.patternType=extended",
            "-c",
            "grep.patternType=default",
        ],
        &[&["a+b*c", "ab"]],
    );
    each(
        ".",
        &[],
        &[
            &["-G", "-E", "-F", "a+b*c", "ab"],
            &["-E", "-F", "-G", "a+b*c", "ab"],
            &["-F", "-G", "-E", "a+b*c", "ab"],
            &["-Fi", "CHAR *"],
            &["-c", "-E", "z{,2}"],
            &["-c", "-E", "a{1,}"],
            &["-G", "a["],
            &["-E", "a["],
            &["("],
            &["-e", "A", "--and"],
            &["--and", "-e", "A"],
            &["-e", "A", ")"],
            &["--not"],
            &[],
            &["--threads=-1", "o"],
            &["-C", "x", "o"],
            &["--color=foo", "o"],
            &["--cached", "--untracked", "o"],
            &["--cached", "o", "HEAD"],
            &["--untracked", "o", "HEAD"],
            &["o", "does-not-exist"],
            &["o", "hello.c", "--"],
            &["o", "HEAD:nonexist"],
            &["--max-count", "0", "foo"],
        ],
    );
}

#[test]
fn paths_depth_and_trees() {
    each(
        ".",
        &[],
        &[
            &["-n", "-e", "test", "HEAD"],
            &["--max-depth", "-1", "-n", "-e", "vvv"],
            &["--max-depth", "0", "-n", "-e", "vvv", "HEAD"],
            &["--no-recursive", "-n", "-e", "vvv", "--", "*"],
            &["--max-depth", "1", "-n", "-e", "vvv"],
            &["--max-depth", "0", "-n", "-e", "vvv", "--", "t", "."],
            &["unusual"],
            &["-z", "unusual", "HEAD"],
            &["vvv", "HEAD:t"],
            &["vvv", "HEAD:t/a/v"],
            &[
                "-e",
                "vvv",
                "-e",
                "Hello",
                "HEAD",
                "main",
                "--",
                "v",
                "hello_world",
            ],
            &["-c", "vvv", "HEAD^{tree}"],
            &["--", "->"],
            &["--", "->", "--", "double-dash"],
            &["-e", "--", "--", "double-dash"],
            &["--cached", "-L", "nothing"],
            &["--untracked", "untr"],
            &["--untracked", "--no-exclude-standard", "untr"],
            &["--no-index", "untr"],
            &["--no-index", "--exclude-standard", "-l", "untr"],
            &["--no-index", "o", "main", "--"],
        ],
    );
    each(
        "t",
        &[],
        &[
            &["-n", "-e", "test"],
            &["--full-name", "-n", "-e", "test", "HEAD"],
            &["unusual"],
            &["vvv", ".."],
            &["--no-index", "vvv"],
            &["--no-index", "-l", "vvv", "a"],
            &["vvv", "HEAD", "--", ".."],
            &["-l", "-e", "test", "-e", "vvv", "--", "../v", "a"],
            &["-h", "vvv"],
        ],
    );
}

#[test]
fn output_modes() {
    each(
        ".",
        &[],
        &[
            &["-l", "-C1", "foo"],
            &["-c", "-C1", "foo"],
            &["-L", "-C1", "nonexistent_string"],
            &["--files-without-match", "--quiet", "nonexistent_string"],
            &["--max-count", "3", "foo"],
            &["--max-count", "1", "--context", "1", "foo_mmap"],
            &["--max-count", "1", "--show-function", "Hello", "hello.ps1"],
            &["--max-count", "1", "-e", "o", "--", "hello.*"],
            &[
                "--max-count",
                "1",
                "--context",
                "1",
                "-e",
                "o",
                "--",
                "hello.*",
            ],
            &["-q", "mmap"],
            &["-q", "qfwfq"],
            &["-C1", "^[yz]"],
            &[
                "--break",
                "-A1",
                "-e",
                "char",
                "-e",
                "lo_w",
                "hello.c",
                "hello_world",
            ],
            &[
                "--heading",
                "-e",
                "char",
                "-e",
                "lo_w",
                "hello.c",
                "hello_world",
            ],
            &["-C1", "--heading", "-n", "^[yz]"],
            &["-z", "-n", "--column", "^[yz]"],
            &["-z", "-c", "^[yz]"],
            &["-z", "--heading", "-n", "^[yz]"],
            &["-c", "^$"],
            &["-3n", "mmap", "file"],
            &["A.", "invalid-utf8"],
        ],
    );
}

#[test]
fn functions() {
    each(
        ".",
        &[],
        &[
            &["-p", "return"],
            &["-p", "-B5", "return"],
            &["-n", "-p", "-B1", "return", "hello.c"],
            &["-W", "return"],
            &["-W", "stdio"],
            &["-n", "-W", "echo", "hello.ps1"],
            &["-n", "-W", "x", "funcs"],
            &["-n", "-W", "-e", "x", "-e", "y", "funcs"],
            &["-n", "-p", "-e", "one", "-e", "y", "funcs"],
            &["-n", "-p", "-W", "func one", "funcs"],
        ],
    );
    each(
        ".",
        &[
            "-c",
            "diff.custom.funcname=^#",
            "-c",
            "core.attributesFile=attrs",
        ],
        &[&["-p", "return"]],
    );
}

#[test]
fn colors() {
    each(
        ".",
        &[],
        &[
            &[
                "--color=always",
                "-A1",
                "-e",
                "char",
                "-e",
                "lo_w",
                "hello.c",
                "hello_world",
            ],
            &[
                "--color=always",
                "-n",
                "-p",
                "-C1",
                "-e",
                "char",
                "-e",
                "lo_w",
            ],
            &[
                "--break",
                "--heading",
                "-n",
                "--color",
                "-e",
                "char",
                "-e",
                "lo_w",
            ],
            &[
                "--color=always",
                "-p",
                "-C3",
                "-e",
                "int",
                "--and",
                "-e",
                "Hello",
                "hello.c",
            ],
            &["--color=always", "-o", "-n", "--column", "char", "hello.c"],
            &["--color=always", "-c", "char"],
            &["--color=always", "-z", "-n", "char", "hello.c"],
            &["--color=always", "-l", "char"],
            &["--color=always", "ina"],
            &["--color=always", "l*", "hello_world"],
        ],
    );
    each(
        ".",
        &[
            "-c",
            "color.grep.selected=blue",
            "-c",
            "color.grep.context=yellow",
            "-c",
            "color.grep.matchContext=reverse",
            "-c",
            "color.grep.function=red",
            "-c",
            "color.grep.separator=green",
        ],
        &[
            &["--color=always", "-e", "^foo", "-e", "bar$", "file"],
            &["--color=always", "-v", "-C1", "-e", "^a+b", "ab"],
            &[
                "--color=always",
                "-n",
                "--column",
                "-p",
                "-C1",
                "-e",
                "lo_w",
                "-e",
                "char",
            ],
        ],
    );
}

#[test]
fn binary_files() {
    each(
        ".",
        &[],
        &[
            &["ina", "bin"],
            &["-ah", "ina", "bin"],
            &["-I", "ina", "bin"],
            &["-c", "ina", "bin"],
            &["-l", "ina", "bin"],
            &["-L", "bar", "bin"],
            &["-F", "ile", "bin"],
            &[".fi", "bin"],
            &["ile", "bin"],
            &["-n", "-A1", "ina"],
            &["-A1", "-e", "ina", "-e", "mmap", "--", "bin", "file"],
            &["-o", "ina"],
        ],
    );
    each(
        ".",
        &["-c", "core.attributesFile=attrs-binary"],
        &[
            &["Hello", "hello_world"],
            &["--cached", "Hello", "hello_world"],
            &["ina", "bin"],
        ],
    );
}

#[test]
fn textconv() {
    let mut fx = fixture();
    let dir = fx.work_dir();
    // The shell that runs the converter eats backslashes.
    let dir = dir.display().to_string().replace('\\', "/");
    let conv = format!("diff.foo.textconv={dir}/q.sh");
    for args in [
        &["--textconv", "Qfile"][..],
        &["Qfile"],
        &["--no-textconv", "Qfile"],
        &["--textconv", "Qfile", "HEAD:bin"],
    ] {
        let mut argv = vec![
            "-c",
            "core.attributesFile=attrs-textconv",
            "-c",
            &conv,
            "grep",
        ];
        argv.extend_from_slice(args);
        fx.compare(&argv).output_only().run();
    }
}

#[test]
fn index_flags() {
    let mut fx = fixture()
        .write("cache-this", "only in the index\n")
        .git(["add", "cache-this"])
        .remove("cache-this")
        .write("ita", "intend to add this\n")
        .git(["add", "-N", "ita"])
        .git(["update-index", "--assume-unchanged", "t/t"])
        .remove("t/t");
    for args in [
        &["test"][..],
        &["only in the index"],
        &["--cached", "only in the index"],
        &["intend to add"],
        &["--cached", "intend to add"],
        &["-L", "--cached", "nothing"],
        &["-L", "nothing"],
    ] {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv).output_only().run();
    }
}

#[test]
fn attribute_pathspecs() {
    let mut fx = Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q"])
        .write("fileA", "content\n")
        .write("fileSet", "content\n")
        .write("fileUnset", "content\n")
        .write("fileValue", "content\n")
        .write("sub/fileSet", "content\n")
        .write("sub/other", "content\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "files"]);
    for args in [
        &["content", "HEAD", "--", ":(attr:label)"][..],
        &["-l", "content", ":(attr:label)"],
    ] {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv).output_only().run();
    }
    let mut fx = fx
        .write(
            ".gitattributes",
            "fileSet label\nfileUnset -label\nfileValue label=foo\n",
        )
        .git(["add", ".gitattributes"])
        .git(["commit", "-q", "-m", "attributes"]);
    for args in [
        &["-l", "content", "HEAD", ":(attr:label)"][..],
        &["-l", "content", "HEAD", ":(attr:label)sub"],
        &["-l", "content", "HEAD", ":(attr:-label)"],
        &["-l", "content", "HEAD", ":(attr:label=foo)"],
        &["-l", "content", "HEAD", ":(attr:label=bar)"],
        &["-l", "^", "HEAD", ":(attr:!label)"],
        &["-l", "content", ":(attr:label)"],
        &["-l", "--cached", "content", ":(attr:!label)"],
    ] {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv).output_only().run();
    }
}

/// A NUL byte in a pattern from `-f` is fatal unless the pattern is a
/// Perl one (t7816).
#[test]
fn nul_in_pattern_file() {
    let mut fx = fixture().write("nul-pattern", b"y\0f");
    for args in [
        &["-f", "nul-pattern", "bin"][..],
        &["-F", "-f", "nul-pattern", "bin"],
        &["-i", "-f", "nul-pattern", "bin"],
        &["-E", "-f", "nul-pattern", "bin"],
    ] {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv).env("LC_ALL", "C").output_only().run();
    }
}

/// Outside a repository an attribute source is fatal as soon as git reads
/// the attributes of a file (t0003 "diff without repository with attr
/// source"); `-a` alone does not read them.
#[test]
fn attr_source_without_repository() {
    let mut fx = Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .write("file", "foo\n");
    for args in [
        &["--no-index", "foo", "file"][..],
        &["--no-index", "-l", "nomatch", "file"],
        &["--no-index", "-a", "foo", "file"],
        &["--no-index", "-a", "-W", "foo", "file"],
        &["--no-index", "-a", "--textconv", "foo", "file"],
    ] {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv)
            .env("GIT_ATTR_SOURCE", "HEAD")
            .output_only()
            .run();
    }
    fx.compare(["--attr-source=HEAD", "grep", "--no-index", "foo", "file"])
        .output_only()
        .run();
}

/// Untracked files are searched among the tracked ones, in the order of
/// their paths.
#[test]
fn untracked_files_in_path_order() {
    each(
        "",
        &[],
        &[
            &["--untracked", "-l", "e"],
            &["--untracked", "-c", "r"],
            &["--untracked", "--no-exclude-standard", "-l", "e"],
            &["--untracked", "-n", "untr\\|vvv"],
            &["--untracked", "-l", "e", "--", "t", "untracked.txt", "z"],
        ],
    );
    each("t", &[], &[&["--untracked", "-l", "e"]]);
}

/// Whether the reference git was built without PCRE: `-P` then dies
/// ("cannot use Perl-compatible regexes when not compiled with
/// USE_LIBPCRE"), so there is nothing to compare with.
fn reference_lacks_pcre(fx: &Fixture) -> bool {
    // A pattern with regex syntax: git searches a plain string without
    // compiling it, so `x` alone would not reveal a missing PCRE.
    let out = fx.git_output(["grep", "-P", "-q", "-e", r"(x)\1"]);
    String::from_utf8_lossy(&out.stderr).contains("USE_LIBPCRE")
}

/// Files for the `-P` tests: repeated words, backreference material,
/// non-ASCII text, invalid UTF-8, a NUL byte, empty lines and no final
/// newline.
fn perl_fixture() -> Fixture {
    Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "abcabc\nhello  world\naa bb cc\nfoo(bar)\nxyzzy\n")
        .write(
            "u.txt",
            "Stra\u{df}e caf\u{e9} \u{c4}rger\n\u{3a3}\u{3af}\u{3c3}\u{3c5}\u{3c6}\u{3bf}\u{3c2}\nabab abab\nfoobar foobaz\n   indented\nA1b2C3\n",
        )
        .write("inv.txt", b"bad \x80\xff bytes aa\nok line aa\n\xc3\xa9\xc3\n")
        .write("bin.dat", b"bin\0ary aa bb\nline2 aa\n")
        .write(
            "r.txt",
            "one two two three\nthe the cat\nrepeat repeat repeat\nabcdcba\n12321 4554\n\nlast",
        )
        .git(["add", "."])
        .git(["commit", "-q", "-m", "initial"])
}

/// What `-P` finds, line by line and match by match, equals git's (PCRE2)
/// for each class of pattern: back-references, look-around, `\K`, atomic
/// groups and possessive quantifiers, Unicode, anchors, errors; with
/// `-i`, `-w`, `-o`, `-c`, `-l`, `--column`, `-A`, in a UTF-8 locale and
/// in the C locale (git's regular expression library is PCRE2).
#[test]
fn perl_patterns_match_git() {
    const PATTERNS: &[&str] = &[
        // Back-references.
        r"(\w)\1",
        r"(a)(b)\2\1",
        r"(\w+) \1",
        r"(?<w>\w+) \k<w>",
        r"(?P<w>\w+) (?P=w)",
        r"(?i)(a)\1",
        r"\b(\w+)\s+\1\b",
        r"(a)|b\1",
        r"(?|(a)|(b))\1",
        r"(a)?\1b",
        r"(?(1)a|b)",
        r"(a)?(?(1)b|c)",
        r"(a|b)(?1)",
        r"(a)\g{-1}",
        r"(\w)(?:\1)+",
        r"(.)\1{2}",
        r"([a-z]+)\d\1",
        r"(.)(.)(.)\3\2\1",
        r"(\d)(\d)\2\1",
        r"(\w+)\w*\1",
        r"\2(a)",
        r"(?<n>a)\k<m>",
        // Look-around and \K.
        r"(?<=a)b",
        r"(?<!a)b",
        r"(?<=\bfoo)ba.",
        r"a(?=b)",
        r"a(?!b)",
        r"(?<=a|bc)d",
        r"(?<=\d{2})\d",
        r"(?<=a+)b",
        r"(?<=\n)hello",
        r"foo\Kbar",
        r"\Kabc",
        r"a\Kb\Kc",
        r"x\Ky",
        r"(?=.*foo)",
        // Atomic groups, possessive quantifiers, recursion.
        r"a++b",
        r"a*+a",
        r"(?>a+)b",
        r"(?>ab|a)b",
        r"(?1)(a)",
        // Unicode and bytes.
        r"(*UTF)\w+",
        r"(*UCP)\w+",
        r"caf\x{e9}",
        r"\xe9",
        r"\p{L}+",
        r"\p{Lu}",
        r"\p{Greek}+",
        r"[[:alpha:]]+",
        r"[[:^alpha:]]+",
        r"(?i)stra\x{df}e",
        r"(?i)\x{c4}rger",
        "(?i)\u{c4}RGER",
        "(?i)\u{3c3}",
        "\u{3a3}\u{3af}\u{3a3}\u{3a5}\u{3a6}\u{39f}\u{3a3}",
        "(?i)\u{3a3}\u{3af}\u{3a3}\u{3a5}\u{3a6}\u{39f}\u{3a3}",
        "\u{1e9e}",
        "(?i)\u{df}",
        "\u{130}",
        r"\bcaf\x{e9}\b",
        r"\x{e9}\b",
        r".\x{e9}",
        r"[\x{e9}]",
        r"(?i)[\x{c9}]",
        r"[\x{100}-\x{200}]",
        r"[^\x00-\x7f]",
        r"\C",
        r"\X",
        // Anchors, empty matches, classes.
        "^",
        "$",
        "^$",
        r"^|x",
        r"a|^",
        r"\s*$",
        r"^\s*",
        r"\b",
        r"\B",
        r"\A",
        r"\z",
        r"\Z",
        r"\G",
        r"x*",
        r"(?m)^a",
        r"(?-m)^a",
        r"(?s).",
        r"\n",
        r"\R",
        r"\h+",
        r"\d+",
        r"\w\b",
        r"[\w-]",
        r"(?x) a b",
        r"(?#c)a",
        r"a|ab",
        r"ab|a",
        r"(a|ab)(c|bcd)",
        r"\Qa(b\E",
        r"a{2,}",
        r"a{,2}",
        // Verbs and limits.
        r"(*NO_JIT)a",
        r"(*NO_JIT)(l)\1",
        r"(*FOO)a",
        r"(*UTF8)a",
        // Errors.
        r"(",
        r"a)",
        r"[",
        r"*a",
        r"+",
        r"\",
        r"[a-\d]",
        r"\8",
        r"(?<",
        r"a{1",
        r"(?#",
    ];
    const OPTIONS: &[&[&str]] = &[
        &[],
        &["-i"],
        &["-w"],
        &["-o"],
        &["-c"],
        &["-l"],
        &["-n", "--column", "-o"],
        &["-a", "-A1"],
    ];
    let mut fx = perl_fixture();
    if fx.is_skipped() || reference_lacks_pcre(&fx) {
        return;
    }
    let mut failures = Vec::new();
    for locale in ["C.UTF-8", "C"] {
        for pattern in PATTERNS {
            // Many options in the C locale add little.
            let options = if locale == "C" {
                &OPTIONS[3..5]
            } else {
                OPTIONS
            };
            for opts in options {
                let mut argv = vec!["grep", "-P"];
                argv.extend_from_slice(opts);
                argv.extend_from_slice(&["-e", pattern]);
                if let Err(m) = fx
                    .compare(&argv)
                    .env("LC_ALL", locale)
                    .output_only()
                    .try_run()
                {
                    failures.push(format!("LC_ALL={locale} {argv:?}\n{}", m.report()));
                }
            }
        }
    }
    assert!(
        failures.is_empty(),
        "{} mismatches:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Several `-P` patterns (a pattern with newlines is a list of them),
/// `--and`/`--not`, `-f` files and `-v` with their look-ahead quirks, and
/// where the error message names the pattern from.
#[test]
fn perl_pattern_lists_and_origins() {
    let mut fx = perl_fixture()
        .write("pf", "ok\n\n(\n")
        .write("pf2", "aa\n\nb+\n");
    if fx.is_skipped() || reference_lacks_pcre(&fx) {
        return;
    }
    let lists: &[&[&str]] = &[
        &["-P", "-o", "-e", "a", "-e", "ab"],
        &["-P", "-o", "-e", "ab", "-e", "a"],
        &["-P", "-o", "-e", "b", "-e", "ab", "a.txt"],
        &["-P", "-n", "-e", "a\nb"],
        &["-P", "-o", "-e", "a\nab"],
        &["-P", "-e", "a", "--and", "-e", "b"],
        &["-P", "-e", "a", "--and", "--not", "-e", "b"],
        &["-P", "-e", "a", "--or", "-e", "x"],
        &["-P", "--all-match", "-e", "a", "-e", "b"],
        &["-P", "-v", "-e", "a"],
        &["-P", "-c", "-v", "-e", r"\z"],
        &["-P", "-f", "pf2"],
        &["-P", "-f", "pf"],
        &["-P", "-e", "a", "-f", "pf"],
        &["-P", "-e", "(", "-e", "a"],
        &["-P", "-e", "a\n(", "-e", "a"],
        &["-P", "("],
        &["-P", "a\n("],
        &["-G", "-e", "a", "-e", r"\("],
        &["-E", "-e", "a\n("],
        &["-P", "-m1", "-e", "a"],
        &["-P", "-m1", "-A1", "-e", "a"],
        &["-P", "-B1", "-e", "xyzzy"],
        &["-P", "-C1", "-e", "last"],
        &["-P", "--untracked", "-e", "a"],
        &["-P", "--cached", "-e", "a"],
        &["-P", "-e", "a", "HEAD"],
        &["-P", "-c", "-e", r"(\w)\1", "HEAD"],
        &["-P", "--threads=1", "-c", "-e", r"(\w)\1"],
        &["-P", "--threads=4", "-c", "-e", r"(\w)\1"],
        &["-P", "--threads=4", "-c", "-e", r"(\w)\1", "HEAD"],
    ];
    for args in lists {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv)
            .env("LC_ALL", "C.UTF-8")
            .output_only()
            .run();
    }
}

/// A search that PCRE2 gives up on is fatal with its message (match
/// limit, JIT stack), also from the threads of a large search.
#[test]
fn perl_limits_are_fatal() {
    let mut long = "x".repeat(3000);
    long.push('c');
    let mut fx = perl_fixture()
        .write("long.txt", format!("{long}\n"))
        .write("b.txt", "aaaaaaaaaaaaaaaaaaaaaaaa\n");
    if fx.is_skipped() || reference_lacks_pcre(&fx) {
        return;
    }
    for args in [
        &["-P", "-c", "-e", "(x|y)*c", "long.txt"][..],
        &["-P", "-c", "-e", "(?:x|y)*c", "long.txt"],
        &["-P", "-c", "-e", "(*NO_JIT)(x|y)*c", "long.txt"],
        &["-P", "-c", "-e", "(*LIMIT_MATCH=10)(a*)*b", "b.txt"],
        &["-P", "-c", "-e", "(a*)*c", "b.txt"],
        &["-P", "-o", "-e", "(x|y)*c", "long.txt"],
    ] {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv)
            .env("LC_ALL", "C.UTF-8")
            .output_only()
            .run();
    }
}

/// Many files on several threads with attributes: the threads render the
/// files their attributes say nothing about, the others (`-diff`,
/// `binary`, `diff=<driver>`, `diff` set on a binary file) are printed
/// as git does; nested `.gitattributes`, an untracked one, names that
/// need quoting and a search from a subdirectory.
#[test]
fn threads_render_with_attributes() {
    let mut fx = Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q", "-b", "main"]);
    let files = if cfg!(windows) { 40 } else { 300 };
    for i in 0..files {
        let body = match i % 4 {
            0 => format!("alpha {i}\nbeta\n"),
            1 => format!("\u{0}binary alpha {i}\n"),
            2 => format!("x\nalpha\talpha {i}\n"),
            _ => "nothing\n".to_string(),
        };
        let name = match i % 9 {
            0 => format!("a/b{}/f{i}.txt", i % 3),
            1 => format!("a/b{}/f{i}.bin", i % 3),
            2 => format!("a/c/sp ace {i}.yml"),
            3 => format!("a/c/d/t\u{e4}b{i}.dat"),
            4 => format!("z/f{i}.dat"),
            _ => format!("a/b{}/g{i}.c", i % 4),
        };
        fx = fx.write(name, body);
    }
    fx = fx
        .write(".gitattributes", "*.bin -diff\n*.c diff=cpp\n")
        .write("a/b1/.gitattributes", "*.txt binary\n")
        .write("a/c/.gitattributes", "*.yml diff\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "x"])
        // Only in the work tree: read before the index's (none here).
        .write("z/.gitattributes", "f4*.dat -diff\n");
    let lists: &[&[&str]] = &[
        &["--threads=4", "alpha"],
        &["--threads=4", "-n", "--column", "alpha"],
        &["--threads=4", "-o", "-h", "alpha"],
        &["--threads=4", "-a", "alpha"],
        &["--threads=4", "-I", "alpha"],
        &["--threads=4", "-c", "alpha"],
        &["--threads=4", "--heading", "-n", "alpha"],
        &["--threads=4", "-z", "alpha"],
        &["--threads=4", "--full-name", "alpha"],
        &["--threads=4", "-p", "alpha"],
        &["--threads=4", "--color=always", "alpha"],
    ];
    for args in lists {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv).output_only().run();
        let mut sub = vec!["-C", "a", "grep"];
        sub.extend_from_slice(args);
        fx.compare(&sub).output_only().run();
    }
}

/// Many files on several threads: the counts, names and lines are those
/// of git (the threads hand over only what the output needs).
#[test]
fn many_files_on_threads() {
    let mut fx = Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q", "-b", "main"]);
    // Windows runners spend minutes per comparison on many small files.
    let files = if cfg!(windows) { 40 } else { 150 };
    for i in 0..files {
        let body = match i % 5 {
            0 => format!("alpha {i}\nbeta\n\ngamma alpha\n"),
            1 => format!("beta {i}\n\n\n"),
            2 => "no newline at the end alpha".to_string(),
            3 => format!("\u{0}binary alpha {i}\n"),
            _ => String::new(),
        };
        fx = fx.write(format!("d{}/f{i}", i % 7), body);
    }
    let mut fx = fx.git(["add", "."]).git(["commit", "-q", "-m", "x"]);
    let lists: &[&[&str]] = &[
        &["--threads=8", "-c", "alpha"],
        &["--threads=8", "-l", "alpha"],
        &["--threads=8", "-L", "alpha"],
        &["--threads=8", "-q", "alpha"],
        &["--threads=8", "-n", "alpha"],
        &["--threads=8", "-I", "-c", "alpha"],
        &["--threads=8", "-c", "-v", "alpha"],
        &["--threads=8", "-c", "-m1", "alpha"],
        &["--threads=8", "-c", "-e", "alpha", "--and", "-e", "beta"],
        &["--threads=8", "-c", "^$"],
        &["--threads=8", "-A1", "alpha"],
        &["--threads=8", "-c", "alpha", "HEAD"],
    ];
    for args in lists {
        let mut argv = vec!["grep"];
        argv.extend_from_slice(args);
        fx.compare(&argv).output_only().run();
    }
}
