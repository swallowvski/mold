//! A response file, the way a build system hands the linker a long command
//! line: everything, including the output name, written into one `@file`, and
//! the half of it a build system keeps to itself -- the remaining inputs in a
//! `@file` next to the options on the command line.

mod common;

use common::{link_ours, load, options, run, run_env, run_image, tools, work};
use std::path::Path;

#[test]
fn a_response_file_links_to_the_same_image_as_the_command_line() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let entry = work.object("entry");
    let answer = work.object("answer");

    // The same link spelled out on the command line, to compare against.
    let direct = work.dir.join("direct.exe");
    link_ours(&work, &direct, &[&entry, &answer]);

    // Written as a build system writes it: one option per line, and names
    // quoted in case the path holds a space.
    let out = work.dir.join("from-rsp.exe");
    let rsp = work.dir.join("link.rsp");
    let text = format!(
        "/MACHINE:X64\r\n/SUBSYSTEM:CONSOLE\r\n/ENTRY:entry\r\n/NODEFAULTLIB\r\n/FIXED\r\n\
         /OUT:\"{}\"\r\n\"{}\"\r\n\"{}\"\r\n",
        out.display(),
        entry.display(),
        answer.display()
    );
    std::fs::write(&rsp, text).expect("a response file");

    let log = work.dir.join("rsp.log");
    let only = format!("@{}", rsp.display());
    let (code, message) =
        run(Path::new(env!("CARGO_BIN_EXE_mold-link")), std::slice::from_ref(&only.as_str()), &log);
    assert_eq!(code, Some(0), "a link from a response file: {message}");
    assert_eq!(run_image(&out), Some(42), "the response-file image did not run");

    // Nothing about the link changed because the arguments came from a file.
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&direct).unwrap(),
        "the same link written as a response file came out different"
    );

    // `lld-link` reads the same file and agrees about the outcome.
    let reference = work.dir.join("lld-rsp.exe");
    let reference_rsp = work.dir.join("lld.rsp");
    std::fs::write(
        &reference_rsp,
        format!(
            "/MACHINE:X64 /SUBSYSTEM:CONSOLE /ENTRY:entry /NODEFAULTLIB /FIXED \
             /OUT:\"{}\" \"{}\" \"{}\"",
            reference.display(),
            entry.display(),
            answer.display()
        ),
    )
    .expect("a response file");
    let only = format!("@{}", reference_rsp.display());
    let code = match tools.lld_link.as_ref() {
        Some(lld) => run(lld, std::slice::from_ref(&only.as_str()), &log).0,
        None => None,
    };
    if code == Some(0) {
        assert_eq!(run_image(&reference), Some(42));
        let (ours, _) = load(&out);
        let (theirs, _) = load(&reference);
        common::assert_loader_fields(&ours, &theirs);
    }
}

#[test]
fn a_response_file_that_cannot_be_read_names_itself() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rel32") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let out = work.dir.join("missing.exe");
    let log = work.dir.join("missing.log");
    let args: Vec<&str> = vec![
        "/MACHINE:X64",
        "/SUBSYSTEM:CONSOLE",
        "/ENTRY:entry",
        "/NODEFAULTLIB",
        "/FIXED",
        "/OUT:missing.exe",
        "@nowhere.rsp",
    ];
    let (code, message) = run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &log);
    assert_eq!(code, Some(1), "a missing response file was accepted");
    assert!(message.contains("nowhere.rsp"), "{message}");
    assert!(!out.exists(), "an output image was written anyway");
}

/// The shape `tests/elf/response-file.sh` links: the object holding the entry
/// on the command line, and the objects that only fill in the symbols it asks
/// for spliced in from a response file. Nothing here can work unless every
/// name in the file was expanded and read.
#[test]
fn a_response_file_beside_the_command_line_supplies_the_remaining_inputs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    // `caller.s` asks for `first` and `second`, which live in two separate
    // objects, and returns their sum: 20 + 22. An exit code of 42 is therefore
    // proof that both files named by the response file were taken in, the way
    // the upstream test needs both `foo` and `bar` resolved.
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    // The whole link on the command line, to compare against.
    let direct = work.dir.join("all-on-the-line.exe");
    link_ours(&work, &direct, &[&caller, &first, &second]);

    let log = work.dir.join("mixed.log");
    let mold_link = Path::new(env!("CARGO_BIN_EXE_mold-link"));

    // One line, both names quoted: what `echo "'b.o' 'c.o'" > rsp` writes for
    // the upstream test, in the quoting Windows uses.
    let rsp = work.dir.join("inputs.rsp");
    std::fs::write(&rsp, format!("\"{}\" \"{}\"", first.display(), second.display()))
        .expect("a response file");
    let out = work.dir.join("mixed.exe");
    let at = format!("@{}", rsp.display());
    let mut args = options(&out);
    args.push(caller.to_string_lossy().into_owned());
    args.push(at);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(mold_link, &args, &log);
    assert_eq!(code, Some(0), "a link from a response file beside the line: {message}");
    assert_eq!(run_image(&out), Some(42), "an object named by the response file was not read");
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&direct).unwrap(),
        "inputs spliced in from a file came out different from the same inputs on the line"
    );

    // One name per line is the other way a build system writes it, and should
    // give back the same bytes.
    let by_line = work.dir.join("mixed-by-line.exe");
    let lines = work.dir.join("inputs-by-line.rsp");
    std::fs::write(&lines, format!("\"{}\"\r\n\"{}\"\r\n", first.display(), second.display()))
        .expect("a response file");
    let at = format!("@{}", lines.display());
    let mut args = options(&by_line);
    args.push(caller.to_string_lossy().into_owned());
    args.push(at);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(mold_link, &args, &log);
    assert_eq!(code, Some(0), "a response file read line by line: {message}");
    assert_eq!(
        std::fs::read(&by_line).unwrap(),
        std::fs::read(&direct).unwrap(),
        "the same response file written one name per line came out different"
    );

    // A response file that lists only one of the two objects has to fail for
    // the symbol the other one defines: that is what says the file was taken
    // as listed rather than quietly satisfied from somewhere else.
    let half = work.dir.join("only-one.rsp");
    std::fs::write(&half, format!("\"{}\"\r\n", first.display())).expect("a response file");
    let short = work.dir.join("half.exe");
    let at = format!("@{}", half.display());
    let mut args = options(&short);
    args.push(caller.to_string_lossy().into_owned());
    args.push(at);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(mold_link, &args, &log);
    assert_eq!(code, Some(1), "a link missing an object named by a response file succeeded");
    assert!(message.contains("second"), "the failure did not name the missing symbol: {message}");
    assert!(!short.exists(), "an output image was written anyway");

    // `lld-link` is given the same spelling and agrees about what the link is.
    let Some(lld_link) = tools.lld_link.as_ref() else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
        return;
    };
    let reference = work.dir.join("lld-mixed.exe");
    let reference_rsp = work.dir.join("lld-inputs.rsp");
    std::fs::write(&reference_rsp, format!("\"{}\" \"{}\"", first.display(), second.display()))
        .expect("a response file");
    let at = format!("@{}", reference_rsp.display());
    let mut args = options(&reference);
    args.push(caller.to_string_lossy().into_owned());
    args.push(at);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(lld_link, &args, &log);
    assert_eq!(code, Some(0), "lld-link refused the same spelling: {message}");
    assert_eq!(run_image(&reference), Some(42), "the reference image did not run");
    let (ours, _) = load(&out);
    let (theirs, _) = load(&reference);
    common::assert_loader_fields(&ours, &theirs);
}

/// The upstream response file wraps each name in single quotes, and mold's ELF
/// front end honours them. On Windows the quote character is `"`, and
/// `lld-link`, measured on this machine, says
/// `error: could not open ''<path>'': invalid argument`: a single quote is an
/// ordinary character of the name, so the file it names does not exist. The
/// COFF front end is expected to refuse the same way, naming what it tried to
/// open and leaving no image behind.
#[test]
fn a_single_quote_in_a_response_file_is_part_of_the_name() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    let rsp = work.dir.join("single-quoted.rsp");
    std::fs::write(&rsp, format!("'{}' '{}'", first.display(), second.display()))
        .expect("a response file");
    let log = work.dir.join("single-quoted.log");
    let at = format!("@{}", rsp.display());

    let check = |program: &Path, out: std::path::PathBuf, who: &str| {
        let mut args = options(&out);
        args.push(caller.to_string_lossy().into_owned());
        args.push(at.clone());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} opened a single-quoted name as a path");
        assert!(message.contains("first.obj"), "{who} did not name the token: {message}");
        assert!(!out.exists(), "{who} wrote an image anyway");
    };
    check(Path::new(env!("CARGO_BIN_EXE_mold-link")), work.dir.join("single-mold.exe"), "mold");
    match tools.lld_link.as_ref() {
        Some(lld) => check(lld, work.dir.join("single-lld.exe"), "lld-link"),
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// A Windows path is full of backslashes, and on Windows a backslash is part of
/// the name rather than an escape character: `tests/elf/response-file-quoting.sh`
/// relies on `\` eating the next character, which would turn the directory
/// `rsp-escape\test` into a carriage return and a tab here. The names below are
/// chosen so that any unescaping at all would break them.
#[test]
fn backslashes_in_a_response_file_are_part_of_the_name() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    // A directory whose separators are followed by `t`, and files whose names
    // start with `f`: `\t` and `\f` are the escapes an ELF response file would
    // read here.
    let deep = work.dir.join("rsp-escape").join("test");
    std::fs::create_dir_all(&deep).expect("a directory to hold the objects");
    let moved_first = deep.join("first.obj");
    let moved_second = deep.join("second.obj");
    std::fs::copy(&first, &moved_first).expect("copy an object");
    std::fs::copy(&second, &moved_second).expect("copy an object");

    let direct = work.dir.join("all-on-the-line.exe");
    link_ours(&work, &direct, &[&caller, &first, &second]);

    let log = work.dir.join("backslashes.log");
    let mold_link = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let spellings = [
        ("unquoted", format!("{} {}", moved_first.display(), moved_second.display())),
        ("quoted", format!("\"{}\" \"{}\"", moved_first.display(), moved_second.display())),
    ];
    for (name, text) in spellings {
        let rsp = work.dir.join(format!("{name}.rsp"));
        std::fs::write(&rsp, text).expect("a response file");
        let out = work.dir.join(format!("{name}.exe"));
        let at = format!("@{}", rsp.display());
        let mut args = options(&out);
        args.push(caller.to_string_lossy().into_owned());
        args.push(at);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(mold_link, &args, &log);
        assert_eq!(code, Some(0), "{name} backslashed names were not opened: {message}");
        assert_eq!(run_image(&out), Some(42), "the {name} image did not run");
        assert_eq!(
            std::fs::read(&out).unwrap(),
            std::fs::read(&direct).unwrap(),
            "the {name} backslashed names linked to a different image"
        );
    }
}

/// The upstream test's second half: a response file holding `\foo\bar` makes
/// mold's ELF front end report `cannot open foobar:`, because the backslashes
/// escaped the letters. On Windows they are the name: `lld-link`, measured,
/// says `could not open '\foo\bar': no such file or directory`. The COFF front
/// end is expected to refuse the name it was given, backslashes and all, and
/// to leave no image behind.
#[test]
fn a_backslashed_name_in_a_response_file_is_refused_by_its_own_name() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let rsp = work.dir.join("backslashed.rsp");
    std::fs::write(&rsp, "\\foo\\bar").expect("a response file");
    let log = work.dir.join("backslashed.log");
    let at = format!("@{}", rsp.display());

    let check = |program: &Path, out: std::path::PathBuf, who: &str| {
        let mut args = options(&out);
        args.push(caller.to_string_lossy().into_owned());
        args.push(at.clone());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} accepted a name that does not exist");
        assert!(message.contains("\\foo\\bar"), "{who} did not name it as given: {message}");
        assert!(!message.contains("foobar"), "{who} unescaped the name: {message}");
        assert!(!out.exists(), "{who} wrote an image anyway");
    };
    check(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        work.dir.join("backslashed-mold.exe"),
        "mold",
    );
    match tools.lld_link.as_ref() {
        Some(lld) => check(lld, work.dir.join("backslashed-lld.exe"), "lld-link"),
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// A quoted name keeps a space inside it, which is what makes quoting worth
/// having: the upstream test leans on the same rule. Both spellings of the same
/// two names are linked -- quoted, and not -- so the test says which one works
/// and which one hands the linker two names that exist nowhere.
#[test]
fn a_quoted_name_with_a_space_in_a_response_file_is_one_input() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    let spaced = work.dir.join("with space");
    std::fs::create_dir_all(&spaced).expect("a directory whose name holds a space");
    let first_here = spaced.join("first.obj");
    let second_here = spaced.join("second.obj");
    std::fs::copy(&first, &first_here).expect("copy an object");
    std::fs::copy(&second, &second_here).expect("copy an object");

    let direct = work.dir.join("all-on-the-line.exe");
    link_ours(&work, &direct, &[&caller, &first, &second]);

    let log = work.dir.join("spaces.log");
    let mold_link = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let write_rsp = |name: &str, text: String| {
        let rsp = work.dir.join(format!("{name}.rsp"));
        std::fs::write(&rsp, text).expect("a response file");
        format!("@{}", rsp.display())
    };
    let quoted = || format!("\"{}\" \"{}\"", first_here.display(), second_here.display());
    let bare_names = || format!("{} {}", first_here.display(), second_here.display());

    let at = write_rsp("spaced-quoted", quoted());
    let out = work.dir.join("spaced.exe");
    let mut args = options(&out);
    args.push(caller.to_string_lossy().into_owned());
    args.push(at);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(mold_link, &args, &log);
    assert_eq!(code, Some(0), "a quoted name with a space was not one input: {message}");
    assert_eq!(run_image(&out), Some(42), "the spaced image did not run");
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&direct).unwrap(),
        "the same objects under a name with a space linked to a different image"
    );

    let at = write_rsp("spaced-bare", bare_names());
    let bare = work.dir.join("spaced-bare.exe");
    let mut args = options(&bare);
    args.push(caller.to_string_lossy().into_owned());
    args.push(at);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(mold_link, &args, &log);
    assert_eq!(code, Some(1), "an unquoted name with a space was taken as one input");
    // The name it tried to open stops at the space, which is the whole point of
    // quoting: the diagnostic should show where the name was cut.
    let cut = format!("{}\\with", work.dir.display());
    assert!(message.contains(&cut), "the failure did not name the truncated name: {message}");
    assert!(!bare.exists(), "an output image was written anyway");

    let Some(lld_link) = tools.lld_link.as_ref() else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
        return;
    };
    let at = write_rsp("lld-spaced", quoted());
    let reference = work.dir.join("lld-spaced.exe");
    let mut args = options(&reference);
    args.push(caller.to_string_lossy().into_owned());
    args.push(at);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(lld_link, &args, &log);
    assert_eq!(code, Some(0), "lld-link refused the quoted name with a space: {message}");
    assert_eq!(run_image(&reference), Some(42), "the reference spaced image did not run");
    let (ours, _) = load(&out);
    let (theirs, _) = load(&reference);
    common::assert_loader_fields(&ours, &theirs);
}

/// `tests/elf/response-file2.sh` hands the linker a single `@file` that names
/// another `@file`, and the object the entry needs is behind that second one.
/// A build system writes this to keep one file per part of a link, so what the
/// inner file holds has to reach the link exactly as if it had been written in
/// the outer one.
#[test]
fn a_response_file_that_names_another_is_expanded_where_it_stands() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    let direct = work.dir.join("all-on-the-line.exe");
    link_ours(&work, &direct, &[&caller, &first, &second]);

    let log = work.dir.join("nested.log");
    let mold_link = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let link_through = |program: &Path, outer: &Path, out: &Path| -> (Option<i32>, String) {
        let mut args = options(out);
        args.push(caller.to_string_lossy().into_owned());
        args.push(format!("@{}", outer.display()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run(program, &args, &log)
    };

    // The outer file holds nothing but `@inner`, and the inner one both objects.
    let inner_both = work.dir.join("inner-both.rsp");
    std::fs::write(&inner_both, format!("\"{}\" \"{}\"", first.display(), second.display()))
        .expect("a response file");
    let outer_only = work.dir.join("outer-only.rsp");
    std::fs::write(&outer_only, format!("@{}", inner_both.display())).expect("a response file");
    let out = work.dir.join("nested.exe");
    let (code, message) = link_through(mold_link, &outer_only, &out);
    assert_eq!(code, Some(0), "a nested response file was not expanded: {message}");
    assert_eq!(run_image(&out), Some(42), "the nested image did not run");
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&direct).unwrap(),
        "inputs reaching the link through a second response file came out different"
    );

    // The two objects split between the outer file and the inner one: what a
    // file contributes sits where its `@` stood.
    let inner_second = work.dir.join("inner-second.rsp");
    std::fs::write(&inner_second, format!("\"{}\"", second.display())).expect("a response file");
    let outer_split = work.dir.join("outer-split.rsp");
    std::fs::write(&outer_split, format!("\"{}\" @{}", first.display(), inner_second.display()))
        .expect("a response file");
    let split = work.dir.join("nested-split.exe");
    let (code, message) = link_through(mold_link, &outer_split, &split);
    assert_eq!(code, Some(0), "a response file split with a nested one: {message}");
    assert_eq!(run_image(&split), Some(42), "the split nested image did not run");
    assert_eq!(
        std::fs::read(&split).unwrap(),
        std::fs::read(&direct).unwrap(),
        "the same inputs split across two response files came out different"
    );

    // Take a name out of the inner file and the symbol it defined is missing:
    // that is what says the inner file was read rather than skipped.
    let inner_half = work.dir.join("inner-half.rsp");
    std::fs::write(&inner_half, format!("\"{}\"", first.display())).expect("a response file");
    let outer_half = work.dir.join("outer-half.rsp");
    std::fs::write(&outer_half, format!("@{}", inner_half.display())).expect("a response file");
    let short = work.dir.join("nested-half.exe");
    let (code, message) = link_through(mold_link, &outer_half, &short);
    assert_eq!(code, Some(1), "a nested response file missing an object linked anyway");
    assert!(message.contains("second"), "the failure did not name the missing symbol: {message}");
    assert!(!short.exists(), "an output image was written anyway");

    // A single quote is part of a name one level down too, as it is at one
    // level (`lld-link` measured, and `a_single_quote_in_a_response_file_is_
    // part_of_the_name` holds at the top level).
    let inner_single = work.dir.join("inner-single.rsp");
    std::fs::write(&inner_single, format!("'{}' '{}'", first.display(), second.display()))
        .expect("a response file");
    let outer_single = work.dir.join("outer-single.rsp");
    std::fs::write(&outer_single, format!("@{}", inner_single.display())).expect("a response file");
    let single = work.dir.join("nested-single.exe");
    let (code, message) = link_through(mold_link, &outer_single, &single);
    assert_eq!(code, Some(1), "a single-quoted name inside a nested file was opened: {message}");
    assert!(!single.exists(), "an output image was written anyway");

    let Some(lld_link) = tools.lld_link.as_ref() else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
        return;
    };
    let reference = work.dir.join("lld-nested.exe");
    let (code, message) = link_through(lld_link, &outer_only, &reference);
    assert_eq!(code, Some(0), "lld-link refused the nested spelling: {message}");
    assert_eq!(run_image(&reference), Some(42), "the reference nested image did not run");
    let (ours, _) = load(&out);
    let (theirs, _) = load(&reference);
    common::assert_loader_fields(&ours, &theirs);
}

/// A response file that names itself, or a pair that names each other, must be
/// refused rather than followed around forever. mold bounds the depth; the
/// wording is not what this checks, only that the link stops with a diagnostic
/// naming the file and writes nothing.
#[test]
fn a_response_file_that_names_itself_is_refused_without_recursing() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let log = work.dir.join("cyclic.log");
    let mold_link = Path::new(env!("CARGO_BIN_EXE_mold-link"));

    let looped = work.dir.join("loop.rsp");
    std::fs::write(&looped, format!("@{}", looped.display())).expect("a response file");
    let crossed = work.dir.join("cycle-a.rsp");
    let crossing = work.dir.join("cycle-b.rsp");
    std::fs::write(&crossed, format!("@{}", crossing.display())).expect("a response file");
    std::fs::write(&crossing, format!("@{}", crossed.display())).expect("a response file");

    let refuse = |program: &Path, outer: &Path, out: std::path::PathBuf, names: &str, who: &str| {
        let mut args = options(&out);
        args.push(caller.to_string_lossy().into_owned());
        args.push(format!("@{}", outer.display()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} followed a circular response file: {names}");
        assert!(message.contains(names), "{who} did not name {names}: {message}");
        assert!(!out.exists(), "{who} wrote an image anyway");
    };
    refuse(mold_link, &looped, work.dir.join("loop.exe"), "loop.rsp", "mold");
    refuse(mold_link, &crossed, work.dir.join("cycle.exe"), "cycle-a.rsp", "mold");
    match tools.lld_link.as_ref() {
        Some(lld) => {
            refuse(lld, &looped, work.dir.join("loop-lld.exe"), "loop.rsp", "lld-link");
            refuse(lld, &crossed, work.dir.join("cycle-lld.exe"), "cycle-a.rsp", "lld-link");
        }
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// The name a nested `@` holds is resolved the way every other name in a
/// response file is: from the directory the linker runs in, not from the
/// directory of the file that names it. Both directions are checked, because a
/// build system that writes a relative `@` expects one answer, not either.
#[test]
fn a_nested_response_file_is_found_from_the_directory_the_link_runs_in() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    let nest = work.dir.join("nest");
    std::fs::create_dir_all(&nest).expect("a directory for the two files");
    let inner = nest.join("inner.rsp");
    std::fs::write(&inner, format!("\"{}\" \"{}\"", first.display(), second.display()))
        .expect("a response file");
    let outer = nest.join("outer.rsp");
    // The nested name is written bare, so it only resolves from the directory
    // the link runs in.
    std::fs::write(&outer, "@inner.rsp").expect("a response file");

    let mold_link = Path::new(env!("CARGO_BIN_EXE_mold-link"));
    let log = work.dir.join("nested-relative.log");
    let link_in = |cwd: &Path, out: &Path| -> (Option<i32>, String) {
        let mut args = options(out);
        args.push(caller.to_string_lossy().into_owned());
        args.push(format!("@{}", outer.display()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        run_env(mold_link, &args, &log, cwd, &[])
    };

    let in_nest = work.dir.join("from-nest.exe");
    let (code, message) = link_in(&nest, &in_nest);
    assert_eq!(code, Some(0), "a nested name was not found from the working directory: {message}");
    assert_eq!(run_image(&in_nest), Some(42), "the nested relative image did not run");

    let outside = work.dir.join("from-outside.exe");
    let (code, message) = link_in(&work.dir, &outside);
    assert_eq!(code, Some(1), "a nested name was found from somewhere else");
    assert!(message.contains("inner.rsp"), "the failure did not name the file: {message}");
    assert!(!outside.exists(), "an output image was written anyway");

    match tools.lld_link.as_ref() {
        Some(lld) => {
            let link_lld_in = |cwd: &Path, out: &Path| -> Option<i32> {
                let mut args = options(out);
                args.push(caller.to_string_lossy().into_owned());
                args.push(format!("@{}", outer.display()));
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                run_env(lld, &args, &log, cwd, &[]).0
            };
            let ok = work.dir.join("lld-from-nest.exe");
            assert_eq!(
                link_lld_in(&nest, &ok),
                Some(0),
                "lld-link found the nested name from a different place"
            );
            let missing = work.dir.join("lld-from-outside.exe");
            assert_eq!(
                link_lld_in(&work.dir, &missing),
                Some(1),
                "lld-link found a nested name the working directory does not hold"
            );
            assert!(!missing.exists(), "the reference wrote an image anyway");
        }
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// The argument file `rustc` hands the linker is written in UTF-16 with a
/// byte-order mark, not the plain text of a hand-written `.rsp`. mold decodes
/// by what the bytes say rather than by the name, so the same two objects have
/// to reach the link and the same image come out.
#[test]
fn a_response_file_written_in_utf16_links_the_same_inputs() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    let direct = work.dir.join("all-on-the-line.exe");
    link_ours(&work, &direct, &[&caller, &first, &second]);

    let text = format!("\"{}\" \"{}\"", first.display(), second.display());
    let mut bytes: Vec<u8> = vec![0xff, 0xfe]; // the little-endian byte-order mark
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    let rsp = work.dir.join("rustc-style.rsp");
    std::fs::write(&rsp, &bytes).expect("a UTF-16 response file");

    let log = work.dir.join("utf16.log");
    let out = work.dir.join("utf16.exe");
    let mut args = options(&out);
    args.push(caller.to_string_lossy().into_owned());
    args.push(format!("@{}", rsp.display()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &log);
    assert_eq!(code, Some(0), "a UTF-16 response file was not read: {message}");
    assert_eq!(run_image(&out), Some(42), "the UTF-16 image did not run");
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&direct).unwrap(),
        "the same inputs handed over in UTF-16 came out different"
    );

    match tools.lld_link.as_ref() {
        Some(lld) => {
            let reference = work.dir.join("lld-utf16.exe");
            let mut args = options(&reference);
            args.push(caller.to_string_lossy().into_owned());
            args.push(format!("@{}", rsp.display()));
            let args: Vec<&str> = args.iter().map(String::as_str).collect();
            let (code, message) = run(lld, &args, &log);
            assert_eq!(code, Some(0), "lld-link refused the UTF-16 file: {message}");
            assert_eq!(run_image(&reference), Some(42), "the reference UTF-16 image did not run");
            let (ours, _) = load(&out);
            let (theirs, _) = load(&reference);
            common::assert_loader_fields(&ours, &theirs);
        }
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// A NUL byte inside a response file has to leave no image behind. The two
/// linkers get there differently -- `lld-link`, measured, reads a NUL as a
/// separator so the name before it survives and the text after it becomes a
/// name that exists nowhere, while mold's COFF front end keeps the NUL inside
/// the name -- so what this checks is the part they agree on: the link fails
/// and nothing is written. `COFF_TEST_REPORTS.md` records the spelling where
/// they do not agree (a NUL at the end of the file).
#[test]
fn a_nul_byte_in_a_response_file_yields_no_image() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    let mut bytes = first.to_string_lossy().into_owned().into_bytes();
    bytes.push(0);
    bytes.extend_from_slice(b"x ");
    bytes.extend_from_slice(second.to_string_lossy().into_owned().as_bytes());
    let rsp = work.dir.join("nulled.rsp");
    std::fs::write(&rsp, &bytes).expect("a response file holding a NUL");

    let log = work.dir.join("nulled.log");
    let at = format!("@{}", rsp.display());
    let refuse = |program: &Path, out: std::path::PathBuf, who: &str| {
        let mut args = options(&out);
        args.push(caller.to_string_lossy().into_owned());
        args.push(at.clone());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} linked a response file holding a NUL");
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
    };
    refuse(Path::new(env!("CARGO_BIN_EXE_mold-link")), work.dir.join("nulled-mold.exe"), "mold");
    match tools.lld_link.as_ref() {
        Some(lld) => refuse(lld, work.dir.join("nulled-lld.exe"), "lld-link"),
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// The upstream test passes an option the linker may not honour through a
/// response file. Windows has no dependency-file option: `lld-link` does not
/// know the name and looks for it as an input file, and MSVC `link.exe`,
/// measured, prints `LNK4044: unrecognized option ... ignored` and links
/// anyway. What a COFF link owes here is the refusal mold's policy asks for --
/// an option it cannot honour is named, and nothing is written -- whether it
/// came from the command line or from a file. The difference from the two
/// reference linkers is recorded in `COFF_TEST_REPORTS.md`.
#[test]
fn an_unsupported_option_in_a_response_file_is_named_and_leaves_no_image() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    let rsp = work.dir.join("unsupported-option.rsp");
    std::fs::write(
        &rsp,
        format!("\"{}\" \"{}\" /NO-SUCH-OPTION-XYZ:1", first.display(), second.display()),
    )
    .expect("a response file");
    let log = work.dir.join("unsupported-option.log");
    let at = format!("@{}", rsp.display());

    let check = |program: &Path, out: std::path::PathBuf, names: bool, who: &str| {
        let mut args = options(&out);
        args.push(caller.to_string_lossy().into_owned());
        args.push(at.clone());
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(program, &args, &log);
        assert_eq!(code, Some(1), "{who} accepted an option it does not implement");
        if names {
            assert!(
                message.contains("/NO-SUCH-OPTION-XYZ"),
                "{who} did not name the option: {message}"
            );
        }
        assert!(!out.exists(), "{who} wrote an image anyway: {message}");
    };
    check(
        Path::new(env!("CARGO_BIN_EXE_mold-link")),
        work.dir.join("unsupported-mold.exe"),
        true,
        "mold",
    );
    match tools.lld_link.as_ref() {
        // `lld-link` fails too, looking the name up as an input file, so the
        // failure and the empty output are compared; its message says nothing
        // about an option, so the naming is not required of it.
        Some(lld) => check(lld, work.dir.join("unsupported-lld.exe"), false, "lld-link"),
        None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
    }
}

/// `tests/elf/option-without-argument.sh` says in its own comment that the
/// options it passes take no argument, so the file standing after each of them
/// is an input file. `/FIXED` and `/NODEFAULTLIB` are that shape in COFF, and a
/// build system puts them wherever it likes: between the objects, and inside a
/// response file. Nothing may be swallowed either way.
#[test]
fn options_that_take_no_argument_leave_the_next_file_an_input() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");

    // Every option in front, the way the rest of the suite writes a link.
    let direct = work.dir.join("options-in-front.exe");
    link_ours(&work, &direct, &[&caller, &first, &second]);

    let log = work.dir.join("no-argument-options.log");
    let mold_link = Path::new(env!("CARGO_BIN_EXE_mold-link"));

    // The two options standing between the objects.
    let out = work.dir.join("options-between.exe");
    let args = vec![
        "/MACHINE:X64".to_owned(),
        "/SUBSYSTEM:CONSOLE".to_owned(),
        "/ENTRY:entry".to_owned(),
        format!("/OUT:{}", out.display()),
        caller.to_string_lossy().into_owned(),
        "/FIXED".to_owned(),
        first.to_string_lossy().into_owned(),
        "/NODEFAULTLIB".to_owned(),
        second.to_string_lossy().into_owned(),
    ];
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(mold_link, &args, &log);
    assert_eq!(code, Some(0), "an option between the objects took its neighbour: {message}");
    assert_eq!(run_image(&out), Some(42), "the interleaved image did not run");
    assert_eq!(
        std::fs::read(&out).unwrap(),
        std::fs::read(&direct).unwrap(),
        "options standing between the objects made a different image"
    );

    // The same order inside a response file, where the tokenizer has to hand
    // options and names over in the order they were written.
    let between_rsp = work.dir.join("between.rsp");
    std::fs::write(
        &between_rsp,
        format!(
            "\"{}\" /FIXED \"{}\" /NODEFAULTLIB \"{}\"",
            caller.display(),
            first.display(),
            second.display()
        ),
    )
    .expect("a response file");
    let from_rsp = work.dir.join("options-between-rsp.exe");
    let mut args = options(&from_rsp);
    args.push(format!("@{}", between_rsp.display()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(mold_link, &args, &log);
    assert_eq!(code, Some(0), "a response file with options between the objects: {message}");
    assert_eq!(run_image(&from_rsp), Some(42), "the interleaved response-file image did not run");
    assert_eq!(
        std::fs::read(&from_rsp).unwrap(),
        std::fs::read(&direct).unwrap(),
        "the same order read from a response file made a different image"
    );

    // An empty search path adds nothing rather than taking the next token.
    let libp_rsp = work.dir.join("libp.rsp");
    std::fs::write(
        &libp_rsp,
        format!(
            "\"{}\" /FIXED \"{}\" /NODEFAULTLIB \"{}\" /LIBPATH:",
            caller.display(),
            first.display(),
            second.display()
        ),
    )
    .expect("a response file");
    let empty_path = work.dir.join("empty-libpath.exe");
    let mut args = options(&empty_path);
    args.push(format!("@{}", libp_rsp.display()));
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let (code, message) = run(mold_link, &args, &log);
    assert_eq!(code, Some(0), "an empty /LIBPATH: took something it should not: {message}");
    assert_eq!(run_image(&empty_path), Some(42), "the empty-search-path image did not run");

    let Some(lld_link) = tools.lld_link.as_ref() else {
        eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)");
        return;
    };
    for (name, rsp) in
        [("lld-options-between.exe", &between_rsp), ("lld-empty-libpath.exe", &libp_rsp)]
    {
        let reference = work.dir.join(name);
        let mut args = options(&reference);
        args.push(format!("@{}", rsp.display()));
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(lld_link, &args, &log);
        assert_eq!(code, Some(0), "lld-link took an option's neighbour as its argument: {message}");
        assert_eq!(run_image(&reference), Some(42), "the reference {name} did not run");
    }
    let (ours, _) = load(&from_rsp);
    let (theirs, _) = load(&work.dir.join("lld-options-between.exe"));
    common::assert_loader_fields(&ours, &theirs);
}

/// An option that needs a value, given none. `lld-link` and MSVC `link.exe` and
/// mold all refuse, and none leaves an image behind. The wording is left to the
/// implementation -- `lld-link` says `missing entry point symbol name` where
/// mold repeats the option it read -- so what is checked is that mold names the
/// option, which is what a build system has to read to fix its command line.
#[test]
fn an_option_written_without_a_value_is_refused() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "rspinputs") else {
        eprintln!("skipped: the fixtures could not be assembled");
        return;
    };
    let caller = work.object("caller");
    let first = work.object("first");
    let second = work.object("second");
    let log = work.dir.join("missing-value.log");

    for option in ["/ENTRY:", "/SUBSYSTEM:", "/MACHINE:"] {
        let out = work.dir.join(format!("no-value-{}.exe", option.trim_matches('/')));
        let mut args = options(&out);
        args.push(option.to_owned());
        for input in [&caller, &first, &second] {
            args.push(input.to_string_lossy().into_owned());
        }
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let (code, message) = run(Path::new(env!("CARGO_BIN_EXE_mold-link")), &args, &log);
        assert_eq!(code, Some(1), "{option} was accepted with no value");
        assert!(message.contains(option), "the failure did not name {option}: {message}");
        assert!(!out.exists(), "an image was written for {option}");

        match tools.lld_link.as_ref() {
            Some(lld) => {
                let reference =
                    work.dir.join(format!("no-value-{}-lld.exe", option.trim_matches('/')));
                let mut args = options(&reference);
                args.push(option.to_owned());
                for input in [&caller, &first, &second] {
                    args.push(input.to_string_lossy().into_owned());
                }
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let (code, _) = run(lld, &args, &log);
                assert_eq!(code, Some(1), "lld-link accepted {option} with no value, unlike mold");
                assert!(!reference.exists(), "the reference wrote an image for {option}");
            }
            None => eprintln!("skipped: no reference linker (set MOLD_COFF_LLD_LINK to lld-link)"),
        }
    }
}
