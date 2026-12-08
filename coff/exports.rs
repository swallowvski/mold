//! Export directives, module-definition files, and PE export tables.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::cmdline::{Args, warn_print};
use crate::directives::unquote;
use crate::symbols::display;

/// One name the image promises to hand out. `/EXPORT:` on the command line,
/// the `EXPORTS` section of a `/DEF:` file, and an object's `.drectve`
/// directives all write these; the Rust compiler puts the two names a
/// proc-macro DLL gives out in the last of them, because its own `.def`
/// file lists no names at all (段階 FIELD-1A).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct ExportSpec {
    /// The name the image answers to.
    pub(crate) external: Vec<u8>,
    /// The name the link has to define, when the directive wrote
    /// `exported=internal`. Empty when it aliases nothing.
    pub(crate) internal: Vec<u8>,
    /// The ordinal the directive pinned with `@<n>`, if it pinned one.
    pub(crate) ordinal: Option<u32>,
    /// `,DATA`: the name is a variable. The table holds a variable and a
    /// function the same way; what differs is the import library's record,
    /// which says a consumer must read the address (段階 FIELD-1B).
    pub(crate) data: bool,
    /// `NONAME`: the ordinal answers, but the name stays out of the table
    /// the loader searches by name.
    pub(crate) noname: bool,
    /// Whether a module definition file wrote the directive. Such a file
    /// can describe what a later build will link, so a name nobody defines
    /// today is a warning there and an error when it was asked out loud.
    pub(crate) from_def: bool,
}

impl ExportSpec {
    /// The name whose address the export directory will hold.
    pub(crate) fn target(&self) -> &[u8] {
        if self.internal.is_empty() { &self.external } else { &self.internal }
    }
}

/// Reads one export directive: `[name][=<other>][@<ordinal>]` followed by
/// comma-separated attributes `FUNCTION`, `DATA`, `NONAME` and `PRIVATE`.
/// The name may be quoted, which is how the directives rustc writes arrive:
/// `/EXPORT:"__rustc_proc_macro_decls_...__",DATA`.
pub(crate) fn parse_export_spec(text: &str, from_def: bool) -> Result<ExportSpec, String> {
    let mut parts = text.split(',');
    let head = parts.next().unwrap_or_default().trim();
    // The alias marker sits outside a quoted name; the ordinal marker may sit
    // on either side of it -- `name@2=other` and `name=other@2` both pin
    // ordinal 2 -- and it is an error wherever it sits if it is not a number.
    let (name_part, alias_part) = match find_outside(head, '=') {
        Some(i) => (&head[..i], Some(&head[i + 1..])),
        None => (head, None),
    };
    fn split_ordinal<'p>(part: &'p str, text: &str) -> Result<(&'p str, Option<u32>), String> {
        // MSVC C++ decorated names start with `?` and use `@` as part of their
        // mangling grammar (`?foo@bar@@YAXXZ`); never split them as an inline
        // ordinal. An explicit ordinal is written separately (`@N` or `,@N`).
        if part.trim_start().starts_with('?') {
            return Ok((part, None));
        }
        match find_outside(part, '@') {
            Some(i) => {
                let digits = part[i + 1..].trim();
                match digits.parse::<u32>() {
                    Ok(n) if (1..=u32::from(u16::MAX)).contains(&n) => Ok((&part[..i], Some(n))),
                    Ok(n) => Err(format!(
                        "/EXPORT:{text}: ordinal {n} is out of the range 1 to {}",
                        u16::MAX
                    )),
                    Err(_) => Err(format!("/EXPORT:{text}: {digits} is not an ordinal")),
                }
            }
            None => Ok((part, None)),
        }
    }
    let (name, name_ordinal) = split_ordinal(name_part, text)?;
    let (alias, alias_ordinal) = match alias_part {
        Some(part) => {
            let (alias, ordinal) = split_ordinal(part, text)?;
            (alias.trim(), ordinal)
        }
        None => ("", None),
    };
    let mut spec = ExportSpec {
        external: unquote(name.trim()).to_owned().into_bytes(),
        internal: unquote(alias).to_owned().into_bytes(),
        ordinal: name_ordinal.or(alias_ordinal),
        data: false,
        noname: false,
        from_def,
    };
    for attr in parts {
        let attr = attr.trim();
        if let Some(digits) = attr.strip_prefix('@') {
            // `,@3` pins the ordinal -- the way the specification writes it,
            // and the one form `lld-link` reads (`COFF-TEST coff-exportspec.sh`
            // item 1). `lld-link` does not split `@` inside a name at all
            // (`answer@1` is a symbol name there); the inline marker this
            // linker also accepts is the `link.exe`-compatible extension,
            // and an inline number wins over a later comma number because
            // it was said closer to the name.
            match digits.parse::<u32>() {
                Ok(n) if (1..=u32::from(u16::MAX)).contains(&n) => {
                    if spec.ordinal.is_none() {
                        spec.ordinal = Some(n);
                    }
                }
                Ok(n) => Err(format!(
                    "/EXPORT:{text}: ordinal {n} is out of the range 1 to {}",
                    u16::MAX
                ))?,
                Err(_) => Err(format!("/EXPORT:{text}: @{digits} is not an ordinal"))?,
            }
            continue;
        }
        match attr.to_ascii_uppercase().as_str() {
            // `FUNCTION` is what the table says anyway, and `PRIVATE`
            // matters only to what a later export may say about the name.
            "" | "FUNCTION" | "PRIVATE" => {}
            "DATA" => spec.data = true,
            "NONAME" => spec.noname = true,
            other => return Err(format!("/EXPORT:{text}: {other} is not an export attribute")),
        }
    }
    // A NONAME export answers through its number, so it must have one;
    // silently making a nameless, unnumbered export is worse than refusing
    // (`COFF-TEST coff-exportspec.sh` item 7; `lld-link` invalidates the
    // whole spec and MSVC answers `LNK1161`).
    if spec.noname && spec.ordinal.is_none() {
        return Err(format!("/EXPORT:{text}: NONAME needs an ordinal to answer with"));
    }
    if spec.external.is_empty() && spec.ordinal.is_none() {
        return Err(format!("/EXPORT:{text}: neither a name or an ordinal is given"));
    }
    Ok(spec)
}

/// The first `marker` outside a quoted run, so `"a@b"` keeps an `@` that a
/// bare name would split on.
fn find_outside(text: &str, marker: char) -> Option<usize> {
    let mut quoted = false;
    for (i, byte) in text.bytes().enumerate() {
        if byte == b'"' {
            quoted = !quoted;
        } else if !quoted && byte == marker as u8 {
            return Some(i);
        }
    }
    None
}

/// What a module definition file said: the name the image calls itself, the
/// exports it declares, and the warnings its reading produced (段階 FIELD-1C).
type DefFile = (Option<String>, Vec<ExportSpec>, Vec<String>);

/// Reads the text of a module definition file. `LIBRARY` and `NAME` say what
/// the image calls itself -- a bare `LIBRARY`, which is what the Rust
/// compiler writes, says nothing and leaves the output's name standing.
/// `EXPORTS` opens a list of export directives, one per line, with the
/// attributes separated by spaces instead of commas. `;` starts a comment.
/// `IMPORTS` opens a section no linker of today resolves: measured against
/// `link.exe` on x64 and x86 alike (LNK4017 per line) and against
/// `lld-link`, which refuses the keyword outright, nobody reads these lines
/// into an import table -- so this linker warns for each line the way
/// `link.exe` does and carries on linking, and a name only that section
/// asked for ends up reported undefined, as the reference reports it too
/// (段階 FIELD-1C).
pub(crate) fn parse_def(file: &str, text: &str) -> Result<DefFile, String> {
    let mut name = None;
    let mut exports = Vec::new();
    let mut warnings = Vec::new();
    let mut in_exports = false;
    let mut in_imports = false;
    for (at, raw) in text.lines().enumerate() {
        let line = raw.split(';').next().unwrap_or_default().trim();
        if line.is_empty() {
            continue;
        }
        let mut words = line.split_whitespace();
        let head = words.next().unwrap_or_default();
        // `link.exe` splits a statement's first word at an `=`: `BASE=...`
        // reads as `BASE ...`, so a module definition file that builds with
        // it builds here too, the keywords keeping today's take-and-ignore
        // policy (`COFF-TEST coff-options-base.sh` expectation 5; `lld-link`
        // refuses both forms). Inside an `EXPORTS` list the `=` belongs to
        // the entry grammar -- `shown = hidden` -- so there the head word
        // stays whole.
        let (first, inline) = if in_exports {
            (head, None)
        } else {
            match head.split_once('=') {
                Some((key, value)) => (key, Some(value)),
                None => (head, None),
            }
        };
        // An `IMPORTS` entry is warned about and skipped under the name it
        // starts with, the grammar never read -- `link.exe` never reads it
        // either on a platform it ignores the section on.
        if in_imports && !is_def_keyword(first) {
            warnings.push(format!(
                "mold-link: {file}({}): {first} statement is not supported for the target \
                 platform and was ignored",
                at + 1
            ));
            continue;
        }
        match first.to_ascii_uppercase().as_str() {
            // Measured against `lld-link`: a `LIBRARY` line's name does not
            // reach the export directory -- the image is named after the
            // output file there -- and only `NAME` says the name the table
            // gives out. A bare `LIBRARY`, which is what the Rust compiler
            // writes, says nothing at all either way.
            "LIBRARY" => in_exports = false,
            "NAME" => {
                // `NAME=foo` carries its name after the `=`; the two-word
                // spelling keeps taking the next word.
                let word = inline.filter(|text| !text.is_empty()).or_else(|| words.next());
                name = word.map(|word| unquote(word).to_owned());
                in_exports = false;
            }
            "EXPORTS" => in_exports = true,
            "IMPORTS" => {
                in_imports = true;
                warnings.push(format!(
                    "mold-link: {file}({}): IMPORTS statement is not supported for the \
                     target platform and was ignored",
                    at + 1
                ));
            }
            "DATA" | "CODE" | "SECTIONS" | "EXPORT_NAME" | "VERSION" | "MEMORY" | "STACKSIZE"
            | "HEAPSIZE" | "BASE" | "ENTRY" | "PROLOGUE" | "EPILOGUE" | "SEGMENTS" | "COMMENT" => {
                in_exports = false;
            }
            _ => {
                if !in_exports {
                    return Err(format!("{first}: not a module definition keyword"));
                }
                let tokens: Vec<&str> = std::iter::once(first).chain(words).collect();
                exports.push(
                    parse_def_entry(&tokens).map_err(|err| {
                        format!("EXPORTS: {}", err.trim_start_matches("/EXPORT:"))
                    })?,
                );
            }
        }
        if !matches!(first.to_ascii_uppercase().as_str(), "IMPORTS") {
            in_imports = false;
        }
    }
    Ok((name, exports, warnings))
}

/// Whether a word opens one of the sections a module definition file knows.
fn is_def_keyword(word: &str) -> bool {
    matches!(
        word.to_ascii_uppercase().as_str(),
        "LIBRARY"
            | "NAME"
            | "EXPORTS"
            | "IMPORTS"
            | "DATA"
            | "CODE"
            | "SECTIONS"
            | "EXPORT_NAME"
            | "VERSION"
            | "MEMORY"
            | "STACKSIZE"
            | "HEAPSIZE"
            | "BASE"
            | "ENTRY"
            | "PROLOGUE"
            | "EPILOGUE"
            | "SEGMENTS"
            | "COMMENT"
    )
}

/// One `EXPORTS` line of a module definition file. Its words are separated
/// by spaces rather than commas and the alias may be written as three words
/// -- `shown = hidden @3` -- so the line is read token by token: the head
/// token keeps the directive's own grammar, `=` says the next word is the
/// internal name, `@n` pins the ordinal wherever it stands, and the rest are
/// the attributes.
fn parse_def_entry(tokens: &[&str]) -> Result<ExportSpec, String> {
    let mut rest = tokens.iter();
    let head = rest.next().copied().unwrap_or_default();
    let (head_tok, mut expect_alias) = match head.strip_suffix('=') {
        Some(prefix) if find_outside(prefix, '=').is_none() => (prefix, true),
        _ => (head, false),
    };
    let mut spec = parse_export_spec(head_tok, true)?;
    for &token in rest {
        if expect_alias {
            spec.internal = unquote(token).as_bytes().to_vec();
            expect_alias = false;
            continue;
        }
        if let Some(alias) = token.strip_prefix('=')
            && !alias.is_empty()
            && spec.internal.is_empty()
        {
            spec.internal = unquote(alias).as_bytes().to_vec();
            continue;
        }
        let upper = token.to_ascii_uppercase();
        if let Some(digits) = upper.strip_prefix('@') {
            match digits.parse::<u32>() {
                Ok(n) if (1..=u32::from(u16::MAX)).contains(&n) && spec.ordinal.is_none() => {
                    spec.ordinal = Some(n);
                }
                _ => return Err(format!("/EXPORT:{token} is not a free ordinal")),
            }
            continue;
        }
        match upper.as_str() {
            "=" => expect_alias = true,
            "NONAME" => spec.noname = true,
            "DATA" => spec.data = true,
            "FUNCTION" | "PRIVATE" => {}
            other => return Err(format!("/EXPORT:{other} is not an export attribute")),
        }
    }
    Ok(spec)
}

/// The bytes of a `.def` file. A Windows editor saves one as UTF-16 as
/// often as not, so a byte-order mark decides the reading.
pub(crate) fn read_def(path: &Path) -> Result<String, String> {
    let bytes = std::fs::read(path)
        .map_err(|err| format!("mold-link: cannot read {}: {err}", path.display()))?;
    if bytes.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16(&units)
            .map_err(|_| format!("mold-link: {}: not valid UTF-16", path.display()));
    }
    String::from_utf8(bytes).map_err(|_| format!("mold-link: {}: not text", path.display()))
}

/// The file the import library goes to: the explicit `/IMPLIB:`, or -- for
/// a DLL with exports that says no other name -- the output's own name
/// wearing `.lib`, which is what MSBuild and CMake hand to a later link
/// (`COFF-TEST coff-implib.sh` item 2; both references write it there). An
/// executable answers for no library, and a DLL exporting nothing leaves a
/// default name unused -- the references disagree on that one, so it stays
/// unwritten either way.
pub(crate) fn import_library_path(args: &Args) -> Option<PathBuf> {
    if !args.dll {
        return None;
    }
    match &args.implib {
        Some(path) => Some(PathBuf::from(path)),
        None if !args.exports.is_empty() => Some(args.output.with_extension("lib")),
        None => None,
    }
}

/// The export directory and everything it points at, in bytes. Every
/// address it holds is a relative one -- the table's own arrays and the
/// symbols it names -- so the values survive a rebasing but are known only
/// once the link is placed, and they ride as patches the linker fills in
/// afterwards (段階 FIELD-1A).
#[derive(Debug)]
pub(crate) struct ExportTable {
    pub(crate) bytes: Vec<u8>,
    /// Where in `bytes` a 32-bit address goes and what it should hold.
    pub(crate) patches: Vec<(usize, ExportTarget)>,
    /// The names the table lists, in the sorted order it lists them, with
    /// the number each answered to -- the same rows the import library
    /// writes out, so a name dropped as a duplicate leaves neither table
    /// nor library (段階 FIELD-1B、`COFF-TEST coff-exportspec.sh` item 6).
    pub(crate) named: Vec<ExportRow>,
    /// What the table calls the image, which is the name every member of
    /// the import library is written after.
    pub(crate) dll_name: Vec<u8>,
}

/// One named row of the export table, handed to the import library too.
#[derive(Debug)]
pub(crate) struct ExportRow {
    pub(crate) name: Vec<u8>,
    pub(crate) ordinal: u32,
    /// Whether the directive pinned the number with `@<n>`.
    pub(crate) pinned: bool,
    /// The `,DATA` attribute, which the import library's record must say.
    pub(crate) data: bool,
}

#[derive(Debug)]
pub(crate) enum ExportTarget {
    /// The table's base RVA plus this offset: a pointer to its own part.
    Inside(u32),
    /// The RVA of a name the link must define, import, or fold onto. Said
    /// so a module definition file's name may be answered with a warning.
    Symbol(Vec<u8>, bool),
}

/// Assembles the table: the 40-byte directory, a function slot per ordinal
/// counting from the base of 1 (a gap left by an explicit ordinal answers
/// with nothing), the names sorted because that is what the loader
/// binary-searches, and the ordinal each name maps to. Explicit `@n`
/// ordinals reserve their slot and name each other when they collide; the
/// rest take the lowest free number in the order the names sort, holes left
/// by the pinned ones staying holes (段階 FIELD-1A、`COFF-TEST
/// coff-exportspec.sh`). A name given twice keeps its first specification
/// and warns; the later one is dropped before its number would be spent.
pub(crate) fn build_export_table(
    specs: &[ExportSpec],
    dll_name: &[u8],
    wx: bool,
) -> Result<ExportTable, String> {
    // A name promised by two directives does not stop the link: `lld-link`
    // keeps the first specification quietly and MSVC `link.exe` warns
    // `LNK4197` while doing the same (`COFF-TEST coff-exportspec.sh` item 6;
    // a refusal here stops real builds). The later specification drops
    // before any ordinal is reserved, so it leaves neither a name nor a hole
    // the table then never fills.
    let mut promised: HashSet<&[u8]> = HashSet::new();
    let specs: Vec<&ExportSpec> = specs
        .iter()
        .filter(|spec| {
            if spec.external.is_empty() || promised.insert(spec.external.as_slice()) {
                return true;
            }
            warn_print(
                wx,
                &format!(
                    "mold-link: warning: {} is exported twice; the first specification is kept",
                    display(&spec.external)
                ),
            );
            false
        })
        .collect();
    // Pinned numbers hold their slots and remember who asked, so a collision
    // can name the counterpart next to the number (`COFF-TEST
    // coff-exportspec.sh` item 3; `lld-link` names one side, MSVC the
    // number).
    let mut taken: HashMap<u32, &[u8]> = HashMap::new();
    let mut ordinals = vec![0u32; specs.len()];
    for (i, spec) in specs.iter().copied().enumerate() {
        if let Some(n) = spec.ordinal {
            if let Some(previous) = taken.get(&n) {
                return Err(format!(
                    "export ordinal {n} is asked for twice: {} and {}",
                    display(previous),
                    display(spec.external.as_slice())
                ));
            }
            taken.insert(n, spec.external.as_slice());
            ordinals[i] = n;
        }
    }
    // Automatic numbers follow the sorted names the loader searches. When
    // any directive pinned a number, the automatic ones continue past the
    // highest -- a hole below a pinned number stays outside the table and
    // one between pinned numbers pads it -- and with no pinned number they
    // start at 1: both references give `abe` 1 behind a `zed`, an `answer`
    // after a pinned 2 takes 3, and `@2` with `@5` spans four slots from
    // base 2 (item 5, measured on lld and MSVC alike). A NONAME export
    // without a number was refused when the directive was read, so every
    // automatic row has a name to sort by.
    let mut automatic: Vec<usize> =
        (0..specs.len()).filter(|i| specs[*i].ordinal.is_none()).collect();
    automatic.sort_by_key(|i| specs[*i].external.clone());
    let first_ordinal = taken.keys().copied().max().unwrap_or(0) + 1;
    for (i, ordinal) in automatic.into_iter().zip(first_ordinal..) {
        ordinals[i] = ordinal;
    }
    // The lowest answered number is the directory's base and the function
    // table spans from it to the highest -- `answer,@3` alone answers 3
    // with a single slot (item 1; the same in both references).
    let base = *ordinals.iter().min().unwrap();
    let functions = (*ordinals.iter().max().unwrap() - base + 1) as usize;
    let mut rows: Vec<(usize, &ExportSpec)> = specs
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, spec)| !spec.noname && !spec.external.is_empty())
        .collect();
    rows.sort_by_key(|(_, spec)| spec.external.clone());
    let names = rows.len();

    let funcs_at = 40usize;
    let names_at = funcs_at + 4 * functions;
    let ords_at = names_at + 4 * names;
    let mut bytes = vec![0u8; ords_at + 2 * names];
    let mut patches: Vec<(usize, ExportTarget)> = Vec::new();
    for (i, spec) in specs.iter().copied().enumerate() {
        let at = funcs_at + 4 * (ordinals[i] - base) as usize;
        patches.push((at, ExportTarget::Symbol(spec.target().to_vec(), spec.from_def)));
    }
    for (row, (si, spec)) in rows.iter().enumerate() {
        bytes[ords_at + 2 * row..ords_at + 2 * row + 2]
            .copy_from_slice(&((ordinals[*si] - base) as u16).to_le_bytes());
        let at = bytes.len() as u32;
        bytes.extend_from_slice(&spec.external);
        bytes.push(0);
        patches.push((names_at + 4 * row, ExportTarget::Inside(at)));
    }
    let dll_at = bytes.len() as u32;
    bytes.extend_from_slice(dll_name);
    bytes.push(0);

    // The directory, in the order the format fixes. Characteristics, the
    // stamp and the version stay zero, as `lld-link` measuredly leaves them.
    bytes[16..20].copy_from_slice(&base.to_le_bytes());
    bytes[20..24].copy_from_slice(&(functions as u32).to_le_bytes());
    bytes[24..28].copy_from_slice(&(names as u32).to_le_bytes());
    for (field, at) in [(12usize, dll_at as usize), (28, funcs_at), (32, names_at), (36, ords_at)] {
        patches.push((field, ExportTarget::Inside(at as u32)));
    }
    Ok(ExportTable {
        bytes,
        patches,
        named: rows
            .iter()
            .map(|(si, spec)| ExportRow {
                name: spec.external.clone(),
                ordinal: ordinals[*si],
                pinned: spec.ordinal.is_some(),
                data: spec.data,
            })
            .collect(),
        dll_name: dll_name.to_vec(),
    })
}
