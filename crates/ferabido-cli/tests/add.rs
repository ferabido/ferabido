// SPDX-License-Identifier: MIT
//! Differential tests of `ferabido add` against the reference git: output,
//! exit code, the resulting index and the object database.

use ferabido_difftest::{Check, Fixture};

fn fixture() -> Fixture {
    Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q"])
        .write("a", "a\n")
        .write("b", "b\n")
        .write("d/c", "c\n")
        .write(".gitignore", "*.log\nbuild/\n")
        .symlink("a", "lnk")
        .git(["add", "a", "b", "d/c", ".gitignore", "lnk"])
        .git(["commit", "-q", "-m", "init"])
        .tick()
        .write("a", "a2\n")
        .write("d/c", "c2\n")
        .write("d/new", "n\n")
        .write("e/f/g", "g\n")
        .write("top", "top\n")
        .write("x.log", "log\n")
        .write("build/out", "o\n")
        .remove("b")
}

const STATE: [Check; 5] = [
    Check::ExitCode,
    Check::Stdout,
    Check::Stderr,
    Check::Index,
    Check::Objects,
];

fn each(dir: &str, cases: &[&[&str]]) {
    for args in cases {
        let mut fx = fixture();
        let mut argv = vec!["add"];
        argv.extend_from_slice(args);
        fx.compare(&argv).in_dir(dir).checks(STATE).run();
    }
}

#[test]
fn paths() {
    each(
        "",
        &[
            &["a"],
            &["-v", "a", "d"],
            &["-v", "."],
            &["-n", "."],
            &["-v", "-A"],
            &["-v", "-u"],
            &["-v", "b"],
            &["-v", "e"],
            &["-v", "*.log"],
            &["-v", "x.log"],
            &["-f", "-v", "x.log"],
            &["nosuch"],
            &["-v", "d/*"],
            &[],
            &["-A", "-u"],
        ],
    );
}

#[test]
fn subdirectory() {
    each(
        "d",
        &[&["-v", "."], &["-v", "new"], &["-v", "-u"], &["-v", "-A"]],
    );
}

#[test]
fn intent_to_add() {
    each(
        "",
        &[
            &["-N", "top"],
            &["-N", "-v", "top", "d"],
            &["-N", "-n", "."],
            &["-N", "-v", "-A"],
            &["-N", "-v", "-u"],
            &["-N", "-v", "a"],
            &["-N", "x.log"],
            &["-N", "-f", "x.log"],
            &["-N", "-v", "b"],
            &["-N", "--chmod=+x", "-v", "top", "a"],
        ],
    );
    // An existing intent-to-add entry: skipped by -N, filled by add / -u.
    for args in [&["-N", "-v", "top"][..], &["-v", "top"], &["-v", "-u"]] {
        let mut fx = fixture().git(["add", "-N", "top"]);
        let mut argv = vec!["add"];
        argv.extend_from_slice(args);
        fx.compare(&argv).checks(STATE).run();
    }
}

#[test]
fn chmod() {
    each(
        "",
        &[
            &["--chmod=+x", "-v", "a", "top"],
            &["--chmod=+x", ".gitignore"],
            &["--chmod=-x", "a"],
            &["--chmod=+x", "--chmod=-x", "a"],
            &["--no-chmod", "a"],
            &["--chmod=+x", "-n", "a", "top"],
            &["--chmod=+x", "-u"],
            &["--chmod=+x", "-A"],
            &["--chmod=+x", "."],
            &["--chmod=+x", "lnk"],
            &["--chmod=-x", "-n", "lnk", "a"],
            &["--chmod=+x"],
            &["--chmod=x", "a"],
            &["--chmod=x"],
            &["--chmod=+x", "nosuch"],
            &["--chmod=+x", "-f", "x.log"],
        ],
    );
    let mut fx = fixture().write_executable("a", "a3\n");
    fx.compare(["add", "--chmod=-x", "a"]).checks(STATE).run();
}

#[test]
fn ignored_and_missing() {
    each(
        "",
        &[
            &["-n", "build/out"],
            &["-n", "build"],
            &["-n", "build/nosuch"],
            &["-n", "build/*"],
            &["-n", "-v", "x.log", "build/out", "top"],
            &["-n", "x.lo?"],
            &["-n", "a", "y.log"],
            &["-v", "a", "nosuch"],
            &["e/f"],
            &["-u", "top"],
            &["-u", "x.log", "nosuch"],
            &["--ignore-missing", "a"],
            &[
                "--ignore-missing",
                "-n",
                "a",
                "nosuch",
                "x.log",
                "build/q",
                "y.log",
            ],
            &["--ignore-missing", "-n", "-v", "y.log", "y.log"],
            &["--ignore-missing", "-n", "build/*"],
            &["--ignore-missing", "-n", "y.lo?"],
            &["--ignore-missing", "-n", "nosuch"],
            &["--ignore-missing", "-n"],
            &["--ignore-missing", "-n", "-f", "y.log"],
            &["--ignore-missing", "-n", "-N", "y.log", "top"],
        ],
    );
    each(
        "d",
        &[&["-n", "../x.log"], &["--ignore-missing", "-n", "../y.log"]],
    );
}

#[test]
fn pathspec_from_file() {
    let cases: &[(&[u8], &[&str])] = &[
        (b"top\nd/new\n", &["-v", "--pathspec-from-file=list"]),
        (
            b"top\0d/new\0",
            &["-v", "--pathspec-from-file=list", "--pathspec-file-nul"],
        ),
        (b"\"top\"\r\nd/new", &["-v", "--pathspec-from-file", "list"]),
        (b"\"top\n", &["--pathspec-from-file=list"]),
        (b"top\n", &["--pathspec-from-file=list", "a"]),
        (b"", &["--pathspec-from-file=list"]),
        (b"", &["-u", "--pathspec-from-file=list"]),
        (b"\n", &["--pathspec-from-file=list"]),
        (b"nosuch\n", &["--pathspec-from-file=list"]),
        (b"top\n", &["--pathspec-from-file=nosuch"]),
        (b"top\n", &["--pathspec-file-nul", "a"]),
    ];
    for (list, args) in cases {
        let mut fx = fixture().write("list", list);
        let mut argv = vec!["add"];
        argv.extend_from_slice(args);
        fx.compare(&argv).checks(STATE).run();
    }
    let mut fx = fixture();
    fx.compare(["add", "-v", "--pathspec-from-file=-"])
        .stdin(&b"top\nd/new\n"[..])
        .checks(STATE)
        .run();
    let mut fx = fixture().write("d/list", "new\n");
    fx.compare(["add", "-v", "--pathspec-from-file=list"])
        .in_dir("d")
        .checks(STATE)
        .run();
}

/// The fixture with `cf` unmerged (stages given as `<mode> <stage>` pairs),
/// set up through a shell alias because the index info comes on stdin.
fn unmerged(stages: &[(&str, u8)], config: &[&str]) -> Fixture {
    let mut script = String::from("!h=$(git hash-object -w a) && printf '");
    for (mode, stage) in stages {
        script.push_str(&format!("{mode} %s {stage}\\tcf\\n"));
    }
    script.push('\'');
    for _ in stages {
        script.push_str(" $h");
    }
    script.push_str(" | git update-index --index-info");
    let mut fx = fixture().git(["-c", &format!("alias.mk={script}"), "mk"]);
    for kv in config {
        let (k, v) = kv.split_once('=').expect("key=value");
        fx = fx.git(["config", k, v]);
    }
    fx
}

#[test]
#[allow(clippy::type_complexity)]
fn unmerged_paths() {
    let both: &[(&str, u8)] = &[("100755", 1), ("100644", 2)];
    let cases: &[(&[(&str, u8)], &[&str], bool, &[&str])] = &[
        (both, &[], true, &["-v", "cf"]),
        (both, &[], false, &["-v", "cf"]),
        (both, &[], false, &["-v", "-u"]),
        (both, &[], true, &["-v", "-A"]),
        (both, &[], true, &["-n", "cf"]),
        (both, &[], true, &["-N", "-v", "cf"]),
        (both, &[], true, &["--chmod=+x", "-v", "cf"]),
        (both, &["core.filemode=false"], true, &["cf"]),
        (
            &[("100755", 1), ("120000", 3)],
            &["core.filemode=false", "core.symlinks=false"],
            true,
            &["cf"],
        ),
    ];
    for (stages, config, file, args) in cases {
        let mut fx = unmerged(stages, config);
        if *file {
            fx = fx.write("cf", "resolved\n");
        }
        let mut argv = vec!["add"];
        argv.extend_from_slice(args);
        fx.compare(&argv).checks(STATE).run();
    }
}

fn with_nested(commits: bool) -> Fixture {
    let mut fx = fixture().git(["init", "-q", "s"]).git(["init", "-q", "s2"]);
    if commits {
        fx = fx
            .git(["-C", "s", "commit", "-q", "--allow-empty", "-m", "s"])
            .git(["-C", "s2", "commit", "-q", "--allow-empty", "-m", "s2"]);
    }
    fx.write("s/inner", "i\n")
}

#[test]
fn embedded_repositories() {
    let cases: &[(bool, &[&str])] = &[
        (true, &["-v", "s"]),
        (true, &["-v", "s/"]),
        (true, &["."]),
        (true, &["-v", "-A"]),
        (true, &["--no-warn-embedded-repo", "-v", "s"]),
        (true, &["-c", "advice.addEmbeddedRepo=false", "s", "s2"]),
        (true, &["-n", "s"]),
        (true, &["-N", "s"]),
        (true, &["s/inner"]),
        (false, &["s"]),
        (false, &["-v", "s", "top"]),
        (false, &["--ignore-errors", "-v", "s", "top"]),
    ];
    for (commits, args) in cases {
        let mut fx = with_nested(*commits);
        let mut argv = vec!["add"];
        if args[0] == "-c" {
            argv = vec!["-c", args[1], "add"];
            argv.extend_from_slice(&args[2..]);
        } else {
            argv.extend_from_slice(args);
        }
        fx.compare(&argv).checks(STATE).run();
    }
    // A tracked submodule whose HEAD moved; one that was removed.
    let base = || {
        with_nested(true).git(["add", "s"]).git([
            "-C",
            "s",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "s2",
        ])
    };
    for args in [&["-v", "s"][..], &["-v", "-u"], &["-N", "-v", "s"]] {
        let mut fx = base();
        let mut argv = vec!["add"];
        argv.extend_from_slice(args);
        fx.compare(&argv).checks(STATE).run();
    }
}

/// A conflicted submodule (gitlink stages, as a merge leaves them) is
/// resolved by the commit checked out in it (t3404 53, 54).
#[test]
fn unmerged_submodule() {
    let script = "!h=$(git -C s rev-parse HEAD) && \
                  printf '160000 %s 1\ts\n160000 %s 2\ts\n160000 %s 3\ts\n' $h $h $h \
                  | git update-index --index-info";
    for args in [&["-v", "s"][..], &["-v", "-u"], &["-v", "."]] {
        let mut fx = with_nested(true).git(["-c", &format!("alias.mk={script}"), "mk"]);
        let mut argv = vec!["add"];
        argv.extend_from_slice(args);
        fx.compare(&argv).checks(STATE).run();
    }
}

#[test]
fn beyond_symlink() {
    for args in [
        &["dl/c"][..],
        &["-n", "dl/c"],
        &["dl/nosuch"],
        &["dl/*"],
        &["top", "dl/c"],
    ] {
        let mut fx = fixture().symlink("d", "dl");
        let mut argv = vec!["add"];
        argv.extend_from_slice(args);
        fx.compare(&argv).checks(STATE).run();
    }
}

/// A tracked file (here the symlink `lnk`) replaced by a directory.
#[test]
fn tracked_file_turned_directory() {
    for args in [
        &["-v", "lnk/f"][..],
        &["-v", "lnk"],
        &["-v", "-A"],
        &["-v", "."],
    ] {
        let mut fx = fixture().remove("lnk").write("lnk/f", "f\n");
        let mut argv = vec!["add"];
        argv.extend_from_slice(args);
        fx.compare(&argv).checks(STATE).run();
    }
}

#[test]
fn filemode_off_new_file() {
    let mut fx = fixture()
        .git(["config", "core.filemode", "false"])
        .write_executable("x", "x\n");
    fx.compare(["add", "x"]).checks(STATE).run();
}

#[test]
fn ignore_errors_option() {
    // Unreadable files cannot be copied into the fixture; t3700 covers
    // them. Here: the option and the configuration parse.
    each(
        "",
        &[
            &["--ignore-errors", "-v", "top"],
            &["--no-ignore-errors", "-v", "top"],
        ],
    );
    let mut fx = fixture().git(["config", "add.ignoreErrors", "true"]);
    fx.compare(["add", "-v", "top"]).checks(STATE).run();
}

/// The converter reads the index `add` holds (not a second copy): CR LF
/// in a tracked file's blob keeps `text=auto` from normalizing it.
#[test]
fn crlf_in_the_index_blob() {
    Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q"])
        .write("crlf.txt", "a\r\nb\r\n")
        .write("lf.txt", "a\nb\n")
        .git(["add", "crlf.txt", "lf.txt"])
        .git(["commit", "-q", "-m", "init"])
        .write(".gitattributes", "*.txt text=auto\n")
        .git(["add", ".gitattributes"])
        .git(["commit", "-q", "-m", "attributes"])
        .tick()
        .write("crlf.txt", "a\r\nb\r\nc\r\n")
        .write("lf.txt", "a\r\nb\r\n")
        .write("new.txt", "n\r\n")
        .compare(["add", "-A"])
        .checks(STATE)
        .run();
}

/// Tracked and new CR LF files (`f.txt`, `+f.txt` sorting before
/// `.gitattributes`, `d/g.txt`, `d/+g.txt`), with `*.txt text eol=lf`
/// in `attrs` staged and deleted from the work tree: the index copy
/// counts only for the files git converts before it takes the deleted
/// file out of the index.
fn index_only_attributes(attrs: &str, tracked: bool) -> Fixture {
    let files = ["+f.txt", "f.txt", "d/g.txt", "d/+g.txt"];
    let mut fx = Fixture::new()
        .ferabido(env!("CARGO_BIN_EXE_ferabido"))
        .git(["init", "-q"])
        .write("base", "base\n")
        .git(["add", "base"])
        .git(["commit", "-q", "-m", "base"]);
    if tracked {
        for f in files {
            fx = fx.write(f, "x\r\ny\r\n");
        }
        fx = fx.git(["add", "."]).git(["commit", "-q", "-m", "files"]);
    }
    fx = fx.tick();
    for f in files {
        fx = fx.write(f, "z\r\nx\r\n");
    }
    fx.write(attrs, "*.txt text eol=lf\n")
        .git(["add", attrs])
        .remove(attrs)
}

#[test]
fn deleted_attributes_in_index() {
    for attrs in [".gitattributes", "d/.gitattributes"] {
        for tracked in [false, true] {
            for args in [
                &["-A"][..],
                &["."],
                &["d"],
                &["-u"],
                &["--ignore-removal", "."],
                &["f.txt", "d/g.txt"],
                &["+f.txt", "f.txt", "d/g.txt", "d/+g.txt"],
                &["-A", "d/g.txt", "d/+g.txt"],
            ] {
                let mut argv = vec!["add"];
                argv.extend_from_slice(args);
                index_only_attributes(attrs, tracked)
                    .compare(&argv)
                    .checks(STATE)
                    .run();
            }
        }
    }
    // Only a file after `.gitattributes` changed: it does not see it.
    let mut fx =
        index_only_attributes(".gitattributes", true).git(["checkout", "--", "+f.txt", "d/+g.txt"]);
    fx.compare(["add", "-A"]).checks(STATE).run();
}

/// `--renormalize` with a tracked file deleted from the work tree.
#[test]
fn renormalize_deleted_file() {
    each(
        "",
        &[
            &["--renormalize", "."],
            &["--renormalize", "-u"],
            &["--renormalize", "a"],
        ],
    );
}
