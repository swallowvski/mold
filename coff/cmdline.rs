//! Command-line options and response file expansion.

use std::ffi::OsString;
use std::hash::Hash;
use std::path::{Path, PathBuf};

use mold_common::fatal;
use xxhash_rust::xxh3;

use crate::cache::TargetKey;
use crate::coff::*;
use crate::directives::{DefaultLibraries, unquote};
use crate::exports::{ExportSpec, parse_def, parse_export_spec, read_def};
use crate::input_files::normalize_input_key;
use crate::layout::name_base;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum IcfMode {
    None,
    Safe,
    All,
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) enum GuardCf {
    #[default]
    Unspecified,
    Disabled,
    Enabled {
        longjmp: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, Hash, PartialEq)]
pub(crate) struct GuardConfig {
    pub(crate) cf: GuardCf,
    pub(crate) ehcont: bool,
}

impl GuardConfig {
    pub(crate) fn cf_enabled(self) -> bool {
        matches!(self.cf, GuardCf::Enabled { .. })
    }

    pub(crate) fn longjmp_enabled(self) -> bool {
        matches!(self.cf, GuardCf::Enabled { longjmp: true })
    }
}

#[derive(Default)]
struct GuardFlagsBuilder {
    cf: Option<bool>,
    no_longjmp: bool,
    ehcont: bool,
}

impl GuardFlagsBuilder {
    fn apply(&mut self, option: &str) -> Result<(), String> {
        match option {
            "CF" => self.cf = Some(true),
            "NO" => *self = Self { cf: Some(false), ..Self::default() },
            "EHCONT" => self.ehcont = true,
            "NOEHCONT" => self.ehcont = false,
            "LONGJMP" => self.no_longjmp = false,
            "NOLONGJMP" => self.no_longjmp = true,
            other => return Err(format!("mold-link: invalid argument to /guard: {other}")),
        }
        Ok(())
    }

    fn finish(self) -> GuardConfig {
        let cf = match self.cf {
            None => GuardCf::Unspecified,
            Some(false) => GuardCf::Disabled,
            Some(true) => GuardCf::Enabled { longjmp: !self.no_longjmp },
        };
        GuardConfig { cf, ehcont: self.ehcont }
    }
}

/// Options for a PE/COFF link.
#[derive(Debug)]
pub(crate) struct Args {
    pub(crate) output: PathBuf,
    /// Whether an `/OUT:` was written at all, even with an empty value. A
    /// command line that says nothing gets the default name the references
    /// derive from the first input; one that says `/OUT:` stays a mistake,
    /// the way `link.exe` refuses it (`COFF-TEST option-without-argument.sh`).
    pub(crate) output_said: bool,
    pub(crate) entry: Option<String>,
    pub(crate) entry_given: bool,
    pub(crate) subsystem: u16,
    /// Whether `/SUBSYSTEM:` was said. A `/DLL` that was not told picks the
    /// subsystem a library gets, which is not the one an unsaid program
    /// picks (measured against `lld-link`, 段階 FIELD-1A).
    pub(crate) subsystem_given: bool,
    pub(crate) is_fixed: bool,
    /// `/DRIVER:UPONLY`: sets `IMAGE_FILE_UP_SYSTEM_ONLY` (`0x4000`) in
    /// `FileHeader.Characteristics`.
    pub(crate) driver_uponly: bool,
    /// `/DRIVER:WDM`: sets `IMAGE_DLLCHARACTERISTICS_WDM_DRIVER` (`0x2000`) in
    /// `OptionalHeader.DllCharacteristics`.
    pub(crate) driver_wdm: bool,
    pub(crate) timestamp: u32,
    pub(crate) dynamic_base: bool,
    pub(crate) cet_compat: bool,
    pub(crate) delay_loads: Vec<String>,
    /// Whether the last valid `/INCREMENTAL` asked for an incremental link.
    /// The warning `lld-link` gives for it is spoken once the whole command
    /// line has been read, so a later `/INCREMENTAL:NO` can cancel it before
    /// the user ever hears about it (`COFF-TEST coff-options-ltcg.sh`, (b)).
    pub(crate) incremental: bool,
    /// `/FORCE[:MULTIPLE]`: duplicate definitions warn and the first stands.
    pub(crate) force_duplicates: bool,
    /// `/FORCE[:UNRESOLVED]`: undefined references warn and their fields are zeroed.
    /// Bare `/FORCE` enables both forms.
    pub(crate) force_unresolved: bool,
    /// `/DLL`: the image is a library. The file header says so, the entry
    /// point is optional (a runtime that keeps its startup elsewhere links
    /// with none), and the exports the `/DEF:` file and `/EXPORT:` options
    /// name get a directory table the loader can search (段階 FIELD-1A).
    pub(crate) dll: bool,
    /// `/IMPLIB:<file>`: the import library a `/DLL` link would name for
    /// linkers of the future. Writing it is the next unit; the option is
    /// taken now so a Cargo command line reaches the link (段階 FIELD-1A).
    pub(crate) implib: Option<String>,
    /// `NAME` and `LIBRARY` lines of a `/DEF:` file, or `/NAME:`: the name
    /// the export directory gives the image. Unsaid, it is the output's.
    pub(crate) dll_name: Option<String>,
    /// Exports asked for by `/EXPORT:` or by a `/DEF:` file's `EXPORTS`
    /// section, in the order the directives came.
    pub(crate) exports: Vec<ExportSpec>,
    pub(crate) inputs: Vec<PathBuf>,
    /// Libraries named by `/DEFAULTLIB:`, in the order given.
    pub(crate) default_libs: Vec<String>,
    /// Aliases named by `/ALTERNATENAME:A=B`, in the order given.
    pub(crate) aliases: Vec<(String, String)>,
    /// Sections named by `/MERGE:.from=.to`, in the order given: a later
    /// directive may ask for another merge, and the order decides which
    /// section ends up holding the bytes.
    pub(crate) merge: Vec<(String, String)>,
    pub(crate) section_attributes: Vec<SectionAttributes>,
    /// Libraries named by `/DISALLOWLIB:`, which the CRT uses to keep a
    /// program from linking the DLL runtime and the static one at once.
    pub(crate) disallow_libs: Vec<String>,
    /// Symbols named by `/INCLUDE:`, which force a reference the program does
    /// not make itself. `libvcruntime.lib(threads.obj)` asks for
    /// `/INCLUDE:_tls_used`, and that is how the CRT's thread-local support
    /// gets into an image that never mentions it.
    pub(crate) include: Vec<String>,
    /// Libraries named by `/WHOLEARCHIVE:`, which the link opens and takes
    /// every member of, whether or not anything asks for them -- the shape
    /// static initializers and self-registering plugins need (`COFF-TEST
    /// whole-archive.sh`).
    pub(crate) whole_archive: Vec<String>,
    /// A bare `/WHOLEARCHIVE`: every library the command line names is whole.
    pub(crate) whole_all: bool,
    /// `/ALIGN:<value>`: the section alignment the image is built on. The
    /// value after the comma is read and dropped, as both references drop it
    /// (`COFF-TEST coff-options-align.sh`).
    pub(crate) align: Option<u32>,
    /// An explicit `/OSVERSION:` declaration overrides the subsystem version
    /// regardless of option order. The operating-system version falls back
    /// to `subsystem_version`, then to 6.0.
    pub(crate) os_version: Option<(u16, u16)>,
    /// The `/SUBSYSTEM:<name>,<v>` version; defaults to 6.0 when absent.
    pub(crate) subsystem_version: Option<(u16, u16)>,
    /// Directories named by `/LIBPATH:`, searched for those names.
    pub(crate) library_paths: Vec<PathBuf>,
    /// `/NODEFAULTLIB`: the names an object's own `.drectve` section asks for
    /// are not linked. A name given on the command line still is: asking not
    /// to have libraries chosen for you is not asking for a refusal.
    pub(crate) no_default_libs: bool,
    /// `/NXCOMPAT[:YES|:NO]`: the image says it can run with DEP. Set unless
    /// told otherwise, as `lld-link` has it set by default (measured `0x8160`
    /// with nothing said, `0x8060` for `/NXCOMPAT:NO`).
    pub(crate) nx_compat: bool,
    pub(crate) guard: GuardConfig,
    /// `/STACK:<reserve>[,<commit>]`: the stack sizes written to the header.
    /// One mention sets both fields of the pair: a commit left unsaid -- or
    /// dropped by a trailing comma -- falls back to the default page, so a
    /// second `/STACK:<reserve>` loses a previously asked-for commit, and an
    /// explicit `0` is stored as zero (all measured against `lld-link`,
    /// `COFF-TEST coff-headers.sh`).
    pub(crate) stack: Option<(u64, u64)>,
    /// `/HEAP:<reserve>[,<commit>]`: the same pair for the process heap.
    pub(crate) heap: Option<(u64, u64)>,
    /// `/BASE:<address>[,<size>]`: the address the image asks for. The size
    /// after a comma is accepted and ignored -- `lld-link` reads no header
    /// field from it either -- and a base no loader can start an image at is
    /// refused rather than written (the `link.exe` side of the measured
    /// split with `lld-link`, `COFF-TEST coff-options-base.sh`).
    pub(crate) base: Option<u64>,
    /// `/DEBUG`: asked for debugging information. The information itself --
    /// a PDB -- comes in stage 4; the option is accepted now so a real Cargo
    /// command line reaches the link instead of being refused.
    pub(crate) debug: bool,
    /// `/MAP[:<file>]`: write a text description of what the image holds. An
    /// empty name means the output name with a `.map` extension.
    pub(crate) map: Option<String>,
    /// `/PDB:<file>`: the name the image's debug information points at. An
    /// empty name means the output name with a `.pdb` extension.
    pub(crate) pdb: Option<String>,
    /// Overrides the PDB path recorded in the image's CodeView record.
    pub(crate) pdb_alt_path: Option<String>,
    pub(crate) pdb_page_size: u32,
    /// Reachability and identical COMDAT folding are separate decisions.
    pub(crate) opt_ref: Option<bool>,
    pub(crate) opt_icf: Option<IcfMode>,
    /// `/MANIFEST:EMBED` places supplied XML in the resource tree. A single
    /// input is stored verbatim, and multiple inputs are merged. An embed
    /// request without input does not synthesize a default manifest.
    pub(crate) manifest: bool,
    pub(crate) manifest_inputs: Vec<String>,
    /// `/WX[:NO]`: warnings become errors. `lld-link` re-speaks the very
    /// sentence it was about to warn with, under `error:`, and the link ends
    /// there with exit 1 (measured on `/INCREMENTAL` with `/OPT:REF`); we do
    /// the same, with our failure prefix (`fatal:`) standing in for its
    /// `error:` -- the house form every refusal of ours takes.
    pub(crate) wx: bool,
}

impl Args {
    pub(crate) fn target_key(&self, defaults: &DefaultLibraries) -> TargetKey {
        let mut hash = xxh3::Xxh3::new();
        // Exhaustive destructuring makes new options opt in to hashing at compile time.
        macro_rules! hash_options {
            ($($field:ident),+ $(,)?) => {
                let Self { output, inputs: _, $($field),+ } = self;
                output.file_name().hash(&mut hash);
                $($field.hash(&mut hash);)+
            };
        }
        hash_options!(
            output_said,
            entry,
            entry_given,
            subsystem,
            subsystem_given,
            is_fixed,
            driver_uponly,
            driver_wdm,
            timestamp,
            dynamic_base,
            cet_compat,
            delay_loads,
            incremental,
            force_duplicates,
            force_unresolved,
            dll,
            implib,
            dll_name,
            exports,
            default_libs,
            aliases,
            merge,
            section_attributes,
            disallow_libs,
            include,
            whole_archive,
            whole_all,
            align,
            os_version,
            subsystem_version,
            library_paths,
            no_default_libs,
            nx_compat,
            guard,
            stack,
            heap,
            base,
            debug,
            map,
            pdb,
            pdb_alt_path,
            pdb_page_size,
            opt_ref,
            opt_icf,
            manifest,
            manifest_inputs,
            wx
        );
        defaults.paths.hash(&mut hash);
        // Relative search and side-output paths are evaluated in the request directory.
        normalize_input_key(Path::new(".")).hash(&mut hash);
        (normalize_input_key(&self.output), hash.digest())
    }

    pub(crate) fn operating_system_version(&self) -> (u16, u16) {
        self.os_version.or(self.subsystem_version).unwrap_or((6, 0))
    }

    pub(crate) fn subsystem_version(&self) -> (u16, u16) {
        self.subsystem_version.unwrap_or((6, 0))
    }
}

/// What the command line asked for: a link, or a message to print and be
/// done. The second is a result rather than an exit so that it stays
/// testable.
#[derive(Debug)]
pub(crate) enum Command {
    // Boxed because the options carry lists: the enum stays small for the
    // callers that only want a message.
    Link(Box<Args>),
    Report(String),
}

/// What `mold-link` takes, and what it does not do yet. A user of
/// `link.exe` should learn the difference here, not by trial and error.
fn usage() -> String {
    [
        &format!("mold-link {}: mold's COFF/PE linker\n\n", env!("CARGO_PKG_VERSION"))[..],
        "usage: mold-link /OUT:<file> /ENTRY:<symbol> [/MACHINE:X64]\n",
        "               [/SUBSYSTEM:CONSOLE|WINDOWS] [/NODEFAULTLIB]\n",
        "               [/DEFAULTLIB:<lib>] [/LIBPATH:<dir>]\n",
        "               [/ALTERNATENAME:<old>=<new>] [/MERGE:<.from>=<.to>]\n",
        "               [/DISALLOWLIB:<lib>] [/INCLUDE:<symbol>] [/FIXED[:YES|:NO]]\n",
        "               [/DLL] [/DEF:<file>] [/EXPORT:<name>] [/IMPLIB:<lib>]\n",
        "               [/NOLOGO] <objects and .lib files...> [@file]\n\n",
        "Links AMD64 COFF objects into a PE32+ image. A static .lib is read as\n",
        "an archive and only the members a link needs are taken from it; an\n",
        "import library's names are answered with an import address table.\n",
        "A library named by /DEFAULTLIB:, by an object's .drectve section, or\n",
        "by an archive's directive member is searched for in the current\n",
        "directory and then in each /LIBPATH:. Where several objects carry a\n",
        "copy of one group (a COMDAT), the first copy is kept. A name nothing\n",
        "defines can be answered with another by /ALTERNATENAME: or by the\n",
        "same directive in a file's directives; __ImageBase names the start of\n",
        "the image.\n\n",
        "Not implemented yet: LTCG/LTO bitcode and non-x64 targets.\n",
        "A .def file's IMPORTS lines are warned about and ignored, the way\n",
        "link.exe handles them on today's platforms. Unsupported options are\n",
        "refused by name.\n",
    ]
    .join("")
}

pub(crate) fn version() -> String {
    match mold_common::GIT_HASH {
        Some(hash) => format!("mold-link {} ({hash})", env!("CARGO_PKG_VERSION")),
        None => format!("mold-link {}", env!("CARGO_PKG_VERSION")),
    }
}

enum ExpandedArg {
    Text(String),
    NonUtf8(OsString),
}

/// Replaces every `@file` argument with the arguments written in that file.
/// `link.exe` reads a response file the way a shell splits a command line: at
/// whitespace, with a quoted run kept together -- which is how a name with a
/// space in it survives. A response file may name another; the depth is
/// bounded so a file pointing at itself is reported instead of looping.
fn expand_response_args(args: Vec<ExpandedArg>) -> Result<Vec<ExpandedArg>, String> {
    expand_at(args, 0)
}

fn expand_at(args: Vec<ExpandedArg>, depth: u32) -> Result<Vec<ExpandedArg>, String> {
    let mut out = Vec::with_capacity(args.len());
    for arg in args {
        let name: Option<&str> = match &arg {
            ExpandedArg::Text(s) => s.strip_prefix('@'),
            ExpandedArg::NonUtf8(os) => {
                if os.as_encoded_bytes().starts_with(b"@") {
                    Some("") // handled below via `to_string_lossy`
                } else {
                    None
                }
            }
        };
        let Some(name_slice) = name else {
            out.push(arg);
            continue;
        };
        let owned_name;
        let name = if let ExpandedArg::NonUtf8(ref os) = arg {
            owned_name = os.to_string_lossy().strip_prefix('@').unwrap_or_default().to_owned();
            owned_name.as_str()
        } else {
            name_slice
        };
        if name.is_empty() {
            return Err("mold-link: @: a response file name is required".to_owned());
        }
        if depth >= 8 {
            return Err(format!(
                "mold-link: {name}: a response file names response files too deeply"
            ));
        }
        let bytes = match std::fs::read(name) {
            Ok(bytes) => bytes,
            Err(err) => {
                return Err(format!("mold-link: @{name}: could not be read: {err}"));
            }
        };
        // `rustc` writes its argument file in UTF-16 with a byte-order mark
        // (measured: it begins `ff fe` and holds one quoted argument per line),
        // while a hand-written `.rsp` is plain text. Decode by what the bytes
        // say rather than by the name.
        let decoded = match decode_response(&bytes) {
            Ok(text) => text,
            Err(err) => {
                return Err(format!("mold-link: @{name}: its contents are not valid text: {err}"));
            }
        };
        // `link.exe` and editors both leave a byte-order mark on occasion.
        let text = decoded.strip_prefix('\u{feff}').unwrap_or(decoded.as_ref());
        // Spliced in place: what a file contributes sits where the `@` stood,
        // so the link sees the order the build system wrote.
        let tokens: Vec<ExpandedArg> =
            split_response(text).into_iter().map(ExpandedArg::Text).collect();
        out.extend(expand_at(tokens, depth + 1)?);
    }
    Ok(out)
}

/// Splits a response file into arguments: whitespace separates them, and a
/// run inside double quotes is one argument even with spaces in it.
///
/// Backslashes before a quotation mark follow the rule `lld-link` measures
/// like (COFF-TEST response-file-quoting.sh, plus the parity spellings):
/// **2n** backslashes then a quote keep n backslashes and open or close the
/// quoted run; **2n+1** keep n backslashes plus one literal `"`, and the run
/// is not closed. A backslash before anything else -- a path separator's
/// second half, a letter, a space, the end of the file -- stays literal in
/// full. Measured on one line each:
///
/// ```text
/// /LIBPATH:"C:\lib\" "C:\lib\providers.lib"  ->  one argument
///     (the archive is never an input; lld fails on the symbols it holds)
/// "C:\a\"b.obj" "second.obj"                 ->  C:\a"b.obj , second.obj
/// "C:\a\\" b.obj                             ->  C:\a\ , b.obj
/// "C:\a\\\"b.obj" second.obj                 ->  C:\a\"b.obj , second.obj
/// C:\dir\"second.obj"                        ->  C:\dir"second.obj
/// ```
pub(crate) fn split_response(text: &str) -> Vec<String> {
    let bytes = text.as_bytes();
    let n = bytes.len();
    let mut out = if n >= 4096 { Vec::with_capacity(n / 32) } else { Vec::new() };
    let mut i = 0usize;
    while i < n {
        while i < n && (bytes[i].is_ascii_whitespace() || bytes[i] == 0) {
            i += 1;
        }
        if i >= n {
            break;
        }
        let mut quoted = false;
        let mut seg_start = i;
        let mut j = i;
        let mut token = String::new();
        let mut use_buf = false;
        let mut end = n;
        let mut next_i = n;
        while j < n {
            let b = bytes[j];
            if b == b'\\' {
                let mut k = j + 1;
                while k < n && bytes[k] == b'\\' {
                    k += 1;
                }
                if k < n && bytes[k] == b'"' {
                    use_buf = true;
                    token.push_str(&text[seg_start..j]);
                    let num_bs = k - j;
                    for _ in 0..num_bs / 2 {
                        token.push('\\');
                    }
                    if num_bs % 2 == 1 {
                        token.push('"');
                    } else {
                        quoted = !quoted;
                    }
                    j = k + 1;
                    seg_start = j;
                } else {
                    // Backslashes not preceding `"` remain literal inside the slice.
                    j = k;
                }
            } else if b == b'"' {
                use_buf = true;
                token.push_str(&text[seg_start..j]);
                quoted = !quoted;
                j += 1;
                seg_start = j;
            } else if b == 0 {
                if quoted {
                    use_buf = true;
                    token.push_str(&text[seg_start..j]);
                    j += 1;
                    seg_start = j;
                } else {
                    end = j;
                    next_i = j + 1;
                    break;
                }
            } else if !quoted && b.is_ascii_whitespace() {
                end = j;
                next_i = j + 1;
                break;
            } else {
                j += 1;
            }
        }
        if use_buf {
            token.push_str(&text[seg_start..end]);
            out.push(token);
        } else {
            out.push(text[seg_start..end].to_owned());
        }
        i = next_i;
    }
    out
}

/// Reads one `/STACK:`-style size the way `lld-link` measures: decimal, a
/// `0x` or `0X` lead as hexadecimal, and a leading `0` as octal (`010` is 8
/// and `08` is not a number at all). A sign, a space, trailing junk or a
/// value past 2^64-1 come back as `None`, and the caller names the value
/// that failed. Sizes are stored whole: `4294967296` keeps all its bits --
/// the header fields are 64-bit -- and `0` stays zero rather than rounding
/// up to a page.
fn parse_link_size(text: &str) -> Option<u64> {
    if text.is_empty() || text.starts_with('+') || text.starts_with('-') {
        return None;
    }
    let (radix, digits) = match text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
        Some(hex) => (16, hex),
        None if text.starts_with('0') => (8, text),
        None => (10, text),
    };
    u64::from_str_radix(digits, radix).ok()
}

/// One `/SUBSYSTEM:<name>,<maj>.<min>` or `/OSVERSION:<maj>.<min>` version:
/// a decimal major with an optional `.` and decimal minor (`6` is 6.0, as
/// both references read it). Anything else comes back as `None` and the
/// caller names the value that failed.
fn parse_version(text: &str) -> Option<(u16, u16)> {
    let (major, minor) = text.split_once('.').unwrap_or((text, ""));
    if major.is_empty() {
        return None;
    }
    let major: u16 = major.parse().ok()?;
    let minor: u16 = if minor.is_empty() { 0 } else { minor.parse().ok()? };
    Some((major, minor))
}

/// Reads `link.exe`-style options. Names are case-insensitive, as in the
/// original, and an option's argument follows a `:`; an option given
/// without one is an error rather than a guess at the next word. A problem
/// comes back as the message to print, so these checks are testable without
/// exiting the process, and the driver decides how loudly to report them.
/// One warning, in the shape every warning of ours takes. With `/WX` the
/// same sentence leaves as an error and the link stops -- `lld-link`'s own
/// behavior, its `error:` rendered in our `fatal:` prefix (段階 WX-IMPL).
/// The message carries its usual prefix; where that prefix holds a
/// `warning:` word, the error reuses the sentence with `error:` in its
/// place, the way `lld-link` repeats `/incremental` verbatim. The switch
/// travels as an argument: what the command line had set when the warning
/// came up is what counts, which is also how `lld-link` answers, parse-time
/// warnings included.
pub(crate) fn warn_print(wx: bool, message: &str) {
    if let Err(msg) = warn_result(wx, message) {
        fatal!("{msg}");
    }
}

pub(crate) fn warn_result(wx: bool, message: &str) -> Result<(), String> {
    if wx {
        return Err(match message.split_once("warning:") {
            Some((head, tail)) => format!("{head}error:{tail}"),
            None => message.to_owned(),
        });
    }
    mold_common::notice!("{message}");
    Ok(())
}

pub(crate) fn parse_args<I>(args: I) -> Result<Command, String>
where
    I: IntoIterator<Item = OsString>,
{
    let mut a = Args {
        output: PathBuf::new(),
        output_said: false,
        incremental: false,
        force_duplicates: false,
        force_unresolved: false,
        entry: None,
        entry_given: false,
        subsystem: IMAGE_SUBSYSTEM_WINDOWS_CUI,
        subsystem_given: false,
        // Moveable unless told otherwise, as `link.exe` and `lld-link` are:
        // the link writes base relocations for every field that holds an
        // address. `/FIXED` strips the need for them, and is what the stage-1
        // tests ask for.
        is_fixed: false,
        driver_uponly: false,
        driver_wdm: false,
        timestamp: 0,
        dynamic_base: true,
        cet_compat: false,
        delay_loads: Vec::new(),
        dll: false,
        implib: None,
        dll_name: None,
        exports: Vec::new(),
        inputs: Vec::new(),
        default_libs: Vec::new(),
        aliases: Vec::new(),
        merge: Vec::new(),
        section_attributes: Vec::new(),
        disallow_libs: Vec::new(),
        include: Vec::new(),
        whole_archive: Vec::new(),
        whole_all: false,
        align: None,
        os_version: None,
        subsystem_version: None,
        library_paths: Vec::new(),
        no_default_libs: false,
        nx_compat: true,
        guard: GuardConfig::default(),
        stack: None,
        heap: None,
        base: None,
        debug: false,
        map: None,
        pdb: None,
        pdb_alt_path: None,
        pdb_page_size: 4096,
        opt_ref: None,
        opt_icf: None,
        manifest: false,
        manifest_inputs: Vec::new(),
        wx: false,
    };

    let mut guard = GuardFlagsBuilder::default();

    // Response files first: everything after this point sees one flat list of
    // arguments, whichever file each came from.
    let raw_args: Vec<ExpandedArg> = args
        .into_iter()
        .map(|arg| match arg.into_string() {
            Ok(text) => ExpandedArg::Text(text),
            Err(os) => ExpandedArg::NonUtf8(os),
        })
        .collect();
    let args = expand_response_args(raw_args)?;

    for arg in args {
        let text = match arg {
            ExpandedArg::Text(text) => text,
            ExpandedArg::NonUtf8(os) => {
                return Err(format!(
                    "mold-link: {}: stage 1 takes arguments that are valid text",
                    os.to_string_lossy()
                ));
            }
        };
        let Some(rest) = text.strip_prefix('/').or_else(|| text.strip_prefix('-')) else {
            a.inputs.push(PathBuf::from(text));
            continue;
        };

        let (name, value) = match rest.split_once(':') {
            Some((name, value)) => (name, Some(value)),
            None => (rest, None),
        };
        let name = name.to_ascii_uppercase();
        let need = || match value {
            Some(value) => Ok(value),
            None => Err(format!("mold-link: /{name}: an argument is required")),
        };

        match name.as_str() {
            "OUT" => {
                a.output = PathBuf::from(need()?);
                a.output_said = true;
            }
            "ENTRY" => {
                a.entry = Some(need()?.to_owned());
                a.entry_given = true;
            }
            "MACHINE" => match need()?.to_ascii_uppercase().as_str() {
                // X64 is what the option says; AMD64 is what the format
                // calls the same thing.
                "X64" | "AMD64" => {}
                other => {
                    return Err(format!("mold-link: /MACHINE:{other}: only X64 images are linked"));
                }
            },
            "SUBSYSTEM" => {
                a.subsystem_given = true;
                let said = need()?;
                let (name, version) = said.split_once(',').unwrap_or((said, ""));
                a.subsystem = match name.to_ascii_uppercase().as_str() {
                    "CONSOLE" => IMAGE_SUBSYSTEM_WINDOWS_CUI,
                    "WINDOWS" => IMAGE_SUBSYSTEM_WINDOWS_GUI,
                    // The names both references carry into the code, which
                    // is all condition 4 asks for -- an image declaring one
                    // of them does not start as a console program, and the
                    // report does not ask it to (`COFF-TEST
                    // coff-subsystem-version.sh`). `EFI_DRIVER` (12) stays
                    // refused, as both references refuse it.
                    "POSIX" => IMAGE_SUBSYSTEM_POSIX_CUI,
                    "NATIVE" => IMAGE_SUBSYSTEM_NATIVE,
                    "EFI_APPLICATION" => IMAGE_SUBSYSTEM_EFI_APPLICATION,
                    other => {
                        return Err(format!(
                            "mold-link: /SUBSYSTEM:{other}: only CONSOLE, WINDOWS, POSIX, NATIVE and EFI_APPLICATION are supported"
                        ));
                    }
                };
                // Accept 5.0 through 6.2 and 10.0 (Windows 10/11, used by Chromium
                // and accepted by lld-link). Keep refusing 0.0, 6.3, 7.0, 11.0, etc.
                if !version.is_empty() || said.ends_with(',') {
                    let pair = match parse_version(version) {
                        Some(pair) => pair,
                        None => {
                            return Err(format!(
                                "mold-link: /SUBSYSTEM:{said}: invalid version: {version}"
                            ));
                        }
                    };
                    if !(((5, 0)..=(6, 2)).contains(&pair) || pair == (10, 0)) {
                        return Err(format!(
                            "mold-link: /SUBSYSTEM:{said}: version {version} names a Windows \
                             that would not start this image"
                        ));
                    }
                    a.subsystem_version = Some(pair);
                }
            }
            // `/OSVERSION:<maj>.<min>` moves only the operating-system pair;
            // the subsystem version keeps its own numbers, and the two
            // options left together do not overwrite one another
            // (`COFF-TEST coff-subsystem-version.sh`, condition 3). A
            // declared 10.0 runs, so this side carries no range of its own;
            // `abc` and the empty value fail naming the value, as with both
            // references.
            "OSVERSION" => {
                let said = need()?;
                a.os_version = match parse_version(said) {
                    Some(pair) => Some(pair),
                    None => {
                        return Err(format!(
                            "mold-link: /OSVERSION:{said}: invalid version: {said}"
                        ));
                    }
                };
            }
            // `/NXCOMPAT` says the image can run with data execution
            // prevention. It is already the default, so the option only ever
            // takes the declaration away (`:NO`) -- measured against
            // `lld-link`, whose `DllCharacteristics` go from `0x8160` to
            // `0x8060` for exactly that.
            "NXCOMPAT" => {
                let yes_or_no = value.map(str::to_ascii_uppercase);
                a.nx_compat = match yes_or_no.as_deref() {
                    None | Some("YES") => true,
                    Some("NO") => false,
                    Some(other) => {
                        return Err(format!("mold-link: /NXCOMPAT:{other}: YES or NO only"));
                    }
                };
            }
            // `/DEBUG` asks for debugging information. What it asks for -- a
            // PDB -- is stage 4; the option is taken now so that a real Cargo
            // command line reaches the link instead of stopping at it.
            // `/DEBUG:NONE` says there is none. `lld-link` writes no PDB at all
            // for it (measured: lld left a 1,024 B image and no PDB, where we
            // wrote a 57,344 B one), and the timing comparison in stage 4
            // depends on that difference being honoured. The other spellings --
            // bare, `:FULL`, `:PARTIAL` -- ask for the debug information we
            // write (段階4-TIMING).
            "DEBUG" => a.debug = !value.is_some_and(|v| v.eq_ignore_ascii_case("NONE")),
            // `/MANIFEST[:EMBED|NO]` and `/MANIFESTINPUT:<file>`: see the
            // fields above. A bare `/MANIFEST` asks for the manifest the same
            // way `:EMBED` does; `lld-link` takes `YES`/`NO` beside those and
            // answers anything else with a usage error, which we follow.
            "MANIFEST" => {
                let kind = value.map(str::to_ascii_uppercase);
                a.manifest = match kind.as_deref() {
                    None | Some("EMBED") | Some("YES") => true,
                    Some("NO") => false,
                    Some(_) => {
                        let other = value.unwrap_or_default();
                        return Err(format!("mold-link: /MANIFEST:{other}: EMBED or NO only"));
                    }
                };
            }
            "MANIFESTINPUT" => a.manifest_inputs.push(value.unwrap_or_default().to_owned()),
            // `/WX[:NO]`: see the field above. A bare `/WX` asks for it; `NO`
            // releases it again wherever it appears on the line, which is how
            // `lld-link` ends up configured -- its last setting wins, and so
            // does ours because the choice is read before any warning can
            // speak (段階 WX-IMPL; lld's own answer follows the position of
            // `/WX` only for warnings raised during parsing, a divergence too
            // small for the real command lines, disclosed).
            "WX" => {
                let kind = value.map(str::to_ascii_uppercase);
                a.wx = match kind.as_deref() {
                    None | Some("YES") => true,
                    Some("NO") => false,
                    Some(_) => {
                        let other = value.unwrap_or_default();
                        return Err(format!("mold-link: /WX:{other}: YES or NO only"));
                    }
                };
            }
            // `/MAP[:<file>]` describes what the image holds. Bytes in an image
            // are relocated, so a text map is the only way to compare, input by
            // input, what two linkers put in (4-A-xix). An unsaid name means
            // the output name with a `.map` extension, as `lld-link` does.
            "MAP" => a.map = Some(value.unwrap_or_default().to_owned()),
            "PDB" => a.pdb = Some(unquote(need()?).to_owned()),
            "PDBALTPATH" => a.pdb_alt_path = Some(unquote(need()?).to_owned()),
            // `/OPT:REF,NOICF`: a comma-separated list of decisions. They are
            // recorded apart because they are apart, and implemented later;
            // an unrecognised word is named rather than silently kept.
            "OPT" => {
                for word in need()?.split(',') {
                    let upper = word.to_ascii_uppercase();
                    match upper.as_str() {
                        "REF" => a.opt_ref = Some(true),
                        "NOREF" => a.opt_ref = Some(false),
                        "ICF" => a.opt_icf = Some(IcfMode::All),
                        "SAFEICF" => a.opt_icf = Some(IcfMode::Safe),
                        "NOICF" => a.opt_icf = Some(IcfMode::None),
                        "NOLLDTAILMERGE" | "LLDTAILMERGE" => {}
                        other if other.starts_with("ICF=") => a.opt_icf = Some(IcfMode::All),
                        other => {
                            mold_common::notice!(
                                "mold-link: /OPT:{other} on the command line is ignored"
                            );
                        }
                    }
                }
            }
            "NATVIS" => {
                need()?;
            }
            // `/NODEFAULTLIB` asks that the linker not choose libraries on
            // the program's behalf, which is what an object's `.drectve`
            // section does. Libraries named out loud still link.
            "DYNAMICBASE" | "CETCOMPAT" => {
                let enabled = match value.map(str::to_ascii_uppercase).as_deref() {
                    None | Some("YES") => true,
                    Some("NO") => false,
                    Some(other) => {
                        return Err(format!("mold-link: /{name}:{other}: YES or NO only"));
                    }
                };
                if name == "DYNAMICBASE" {
                    a.dynamic_base = enabled;
                } else {
                    a.cet_compat = enabled;
                }
            }
            "TIMESTAMP" => {
                let text = need()?;
                a.timestamp =
                    parse_link_size(text).and_then(|v| u32::try_from(v).ok()).ok_or_else(|| {
                        format!("mold-link: /TIMESTAMP:{text}: invalid timestamp: {text}")
                    })?;
            }
            "PROFILE" => {
                if value.is_some() {
                    return Err("mold-link: /PROFILE takes no argument".to_owned());
                }
                a.opt_ref = Some(true);
                a.opt_icf = Some(IcfMode::None);
                a.incremental = false;
                a.is_fixed = false;
            }
            "PDBPAGESIZE" => {
                let text = need()?;
                let Some(size @ (4096 | 8192 | 16384 | 32768)) = parse_link_size(text) else {
                    return Err(format!(
                        "mold-link: /PDBPAGESIZE:{text}: must be 4096, 8192, 16384, or 32768"
                    ));
                };
                a.pdb_page_size = size as u32;
            }
            "PDBSOURCEPATH" => {
                let _ = unquote(need()?);
            }
            "MANIFESTUAC" => {}
            "IGNORE" => {
                let _ = need()?;
            }
            // Descriptor emission is a separate task; retain each requested DLL.
            "DELAYLOAD" => a.delay_loads.push(unquote(need()?).to_owned()),
            "LLDIGNOREENV" | "PREFETCH-INPUTS" | "-COLOR-DIAGNOSTICS" | "-NO-COLOR-DIAGNOSTICS" => {
            }
            "DEMANGLE" => match value.map(str::to_ascii_uppercase).as_deref() {
                None | Some("YES") | Some("NO") => {}
                Some(other) => {
                    return Err(format!("mold-link: /DEMANGLE:{other}: YES or NO only"));
                }
            },
            "ERRORLIMIT" => {
                let text = need()?;
                if text.parse::<u64>().is_err() {
                    return Err(format!("mold-link: /ERRORLIMIT:{text}: invalid limit: {text}"));
                }
            }
            "CALL-GRAPH-PROFILE-SORT" => match value.map(str::to_ascii_uppercase).as_deref() {
                None | Some("YES") | Some("NO") => {}
                Some(other) => {
                    return Err(format!(
                        "mold-link: /CALL-GRAPH-PROFILE-SORT:{other}: YES or NO only"
                    ));
                }
            },
            "NODEFAULTLIB" => a.no_default_libs = true,
            // A library to search for whether or not it is named as an
            // input. `libcmt` and `libcmt.lib` name the same file, and
            // `link.exe` quotes the name when it contains a space.
            "DEFAULTLIB" => a.default_libs.push(unquote(need()?).to_owned()),
            // A name the program asks for that nothing defines, answered with
            // another name: `/ALTERNATENAME:wanted=real`. The CRT uses this
            // for the hooks it wants a program to call without any object
            // having to provide them.
            "ALTERNATENAME" => a.aliases.push(parse_alias(need()?)?),
            // Move the bytes of one output section into another. The CRT asks
            // for this in its directives (`/MERGE:.rtc=.rdata` in
            // `initsect.obj`, `/merge:.CRT=.rdata` in `initializers.obj`), and
            // the option name reaches us in either spelling because the
            // directive parser folds it to upper case.
            "MERGE" => a.merge.push(parse_merge(need()?)?),
            "SECTION" => a.section_attributes.push(parse_section_attributes(need()?)?),
            // A library the link must not open, however it was asked for.
            "DISALLOWLIB" => a.disallow_libs.push(unquote(need()?).to_owned()),
            // A reference the link has to make even though no object asks:
            // `/INCLUDE:<symbol>`. A value that says no name is recorded
            // here and refused once the inputs have been opened -- so the
            // split spelling `/INCLUDE: wanted` still answers with the file
            // it could not open, as both references do (`COFF-TEST
            // undefined.sh`).
            "INCLUDE" => a.include.push(unquote(need()?).to_owned()),
            // `/WHOLEARCHIVE:<lib>` pulls every member of one library into
            // the image; bare `/WHOLEARCHIVE` says every library on the
            // command line (`COFF-TEST whole-archive.sh`; MSVC's document
            // and `lld-link` agree). A colon that says no name is refused
            // the way `link.exe` does with LNK1146 -- `lld-link` reads it as
            // a silent no-op, and the empty `/INCLUDE:` showed what that
            // silence costs.
            "WHOLEARCHIVE" => match value {
                None => a.whole_all = true,
                Some(text) => {
                    let name = unquote(text);
                    if name.is_empty() {
                        return Err("mold-link: /WHOLEARCHIVE: an argument is required".to_owned());
                    }
                    a.whole_archive.push(name.to_owned());
                }
            },
            // `/THROWINGNEW`: accepted, no effect measured. `lld-link` takes it
            // on the command line and writes the same image with or without it;
            // it does not recognise the `:NO` form and reads that as an input
            // file, which we do not imitate.
            "THROWINGNEW" => {
                let _ = value;
            }
            // `/GUARDSYM:<symbol>,S`: read and set aside. `lld-link` does not
            // pull a member for it (measured in the guard-symbol test); the
            // table it feeds is not built from modern inputs either way.
            "GUARDSYM" => {
                let _ = unquote(need()?);
            }
            "GUARD" => {
                let Some(value) = value else {
                    return Err(
                        "mold-link: /GUARD: expected options; a bare /GUARD is only ever a file \
                         name to lld-link"
                            .to_owned(),
                    );
                };
                for option in value.to_ascii_uppercase().split(',') {
                    guard.apply(option)?;
                }
            }
            "LIBPATH" => a.library_paths.push(PathBuf::from(need()?)),
            // `/DLL`: write a library. `lld-link` needs no companion option
            // beyond the exports; the loader starts a DLL only if its link
            // named a startup (段階 FIELD-1A).
            "DLL" => a.dll = true,
            // The import library to name for the DLL. Reading a `.lib` we
            // wrote is a later unit; writing one is what a linker of the
            // future will measure, so the option is only taken for now.
            "IMPLIB" => a.implib = Some(unquote(need()?).to_owned()),
            // The name the export directory gives the image, when the output
            // file's name should not be it.
            "NAME" => a.dll_name = Some(unquote(need()?).to_owned()),
            // A name the image gives out: `/EXPORT:<name>[=<other>][@<ord>][,DATA]`.
            "EXPORT" => a.exports.push(
                parse_export_spec(need()?, false).map_err(|err| format!("mold-link: {err}"))?,
            ),
            // A module definition file. `EXPORTS` entries are exports, and
            // `LIBRARY`/`NAME` says what the image calls itself (段階
            // FIELD-1A); an `IMPORTS` section is warned about line by line
            // and skipped, the way `link.exe` handles it (段階 FIELD-1C).
            "DEF" => {
                let path = PathBuf::from(unquote(need()?));
                let text = read_def(&path)?;
                let (name, exports, warnings) = parse_def(&path.display().to_string(), &text)
                    .map_err(|err| format!("mold-link: {}: {err}", path.display()))?;
                for warning in warnings {
                    warn_print(a.wx, &warning);
                }
                if name.is_some() {
                    a.dll_name = name;
                }
                a.exports.extend(exports);
            }
            // `/FIXED` alone fixes the base. `/FIXED:NO` asks for ASLR,
            // which stage 1 cannot write yet, so it is kept as false and
            // the check below says so rather than silently fixing the base.
            "FIXED" => {
                let yes_or_no = value.map(str::to_ascii_uppercase);
                a.is_fixed = match yes_or_no.as_deref() {
                    None | Some("YES") => true,
                    Some("NO") => false,
                    Some(other) => {
                        return Err(format!("mold-link: /FIXED:{other}: YES or NO only"));
                    }
                };
            }
            // `/INCREMENTAL:NO` asks for what a plain link already is, so it
            // changes nothing. A bare `/INCREMENTAL` is answered the way
            // `lld-link` answers it -- a warning that reference elimination is
            // on, not a refusal -- because build systems pass it to linkers that
            // cannot honour it (measured: lld exits 0 with `ignoring
            // '/incremental' because REF is enabled; use '/opt:noref' to
            // disable`). lld reads `/INCREMENTAL:YES` as a file name and fails;
            // we take it as the same request as a bare `/INCREMENTAL`.
            "INCREMENTAL" => match value.map(str::to_ascii_uppercase).as_deref() {
                None | Some("YES") | Some("TRUE") | Some("ON") => a.incremental = true,
                // A later NO says the request is withdrawn; `lld-link` and
                // `link.exe` both stay silent when the last valid word is
                // NO, so nothing will be spoken at the end either.
                Some("NO") | Some("FALSE") | Some("OFF") => a.incremental = false,
                Some(other) => {
                    return Err(format!("mold-link: /INCREMENTAL:{other}: YES or NO only"));
                }
            },
            // `/DRIVER`, `/DRIVER:UPONLY`, `/DRIVER:WDM`, and comma-joined
            // combinations (e.g. `/DRIVER:UPONLY,WDM` / `/DRIVER:WDM,UPONLY`).
            // Bare `/DRIVER` leaves headers unchanged (the two references
            // disagree on its extra effects); `:UPONLY` sets
            // `IMAGE_FILE_UP_SYSTEM_ONLY` (`0x4000`) in `FileHeader.Characteristics`,
            // and `:WDM` sets `IMAGE_DLLCHARACTERISTICS_WDM_DRIVER` (`0x2000`) in
            // `OptionalHeader.DllCharacteristics`. Any unknown or empty sub-value
            // is refused naming the option and the sub-value (`COFF-TEST
            // coff-options-driver.sh`).
            "DRIVER" => match value {
                None => {}
                Some("") => {
                    return Err("mold-link: /DRIVER:: no sub-value after the colon".to_owned());
                }
                Some(text) => {
                    for part in text.split(',') {
                        if part.eq_ignore_ascii_case("UPONLY") {
                            a.driver_uponly = true;
                        } else if part.eq_ignore_ascii_case("WDM") {
                            a.driver_wdm = true;
                        } else {
                            return Err(format!(
                                "mold-link: /DRIVER:{text}: unknown /DRIVER sub-value '{part}'; expected UPONLY or WDM"
                            ));
                        }
                    }
                }
            },
            // `/LATEST` and `/LATEST:<anything>`: accepted and ignored. The
            // measured current `link.exe` warns that the option is invalid
            // and links the unchanged, runnable image (`LNK4044`), while
            // `lld-link` does not parse the name at all and opens it as an
            // input file -- the acceptance therefore rests on the MSVC side
            // (`COFF-TEST coff-options-latest.sh`, condition 1, the same
            // treatment `/INCREMENTAL` gets; the version declarations stay
            // what the plain link writes, which already match `lld-link`).
            // The empty spelling is the one shape all three refuse and stays
            // a refusal (condition 2).
            "LATEST" => {
                if value == Some("") {
                    return Err("mold-link: /LATEST:: no sub-value after the colon".to_owned());
                }
            }
            // `/LTCG` in every shape a build system writes it: whole-program
            // code generation is not what this linker does, but measured on
            // `lld-link` (`COFF-TEST coff-options-ltcg.sh`, (a)) the option
            // is accepted in silence and the image that follows --
            // `DllCharacteristics`, `SizeOfImage`, every data directory -- is
            // the image of the plain link. `link.exe` accepts the bare and
            // `:OFF` spellings too (with an information line for the bare
            // one), and the `:NOINSTRUMENT`/`:PGINSTRUMENT` derivatives it
            // refuses, `lld-link` takes. The lld side is kept here because
            // the failing call we must clear (Chromium, MSBuild/CMake LTCG
            // configurations) reaches the linker with these options and
            // stops at the refusal. Nothing is added to the image: no LTCG
            // section, no table -- the references add none either.
            "LTCG" => {}
            // Bare FORCE enables both forms; suffixed options accumulate separately.
            "FORCE" => match value.map(str::to_ascii_uppercase).as_deref() {
                None => {
                    a.force_duplicates = true;
                    a.force_unresolved = true;
                }
                Some("MULTIPLE") => a.force_duplicates = true,
                Some("UNRESOLVED") => a.force_unresolved = true,
                Some(other) => {
                    return Err(format!("mold-link: /FORCE:{other}: MULTIPLE or UNRESOLVED only"));
                }
            },
            // `/BASE:<address>[,<size>]`: the load address, written to the
            // optional header's `ImageBase`. Measured against `lld-link`
            // (`COFF-TEST coff-options-base.sh`): hexadecimal and decimal
            // both read, the size after a comma is accepted and ignored, and
            // a value that is not a plain unsigned number fails naming it.
            // The two references part company on bases no loader can start an
            // image at -- `lld-link` writes `0` and `0x1000` as asked and
            // silently drops `0xFFFFFFFFFFFFFFFF` to the default, while
            // `link.exe` refuses all three -- so this linker keeps the
            // `link.exe` side and refuses anything outside
            // [MIN_IMAGE_BASE, MAX_IMAGE_BASE] that is not on the 64 KB
            // allocation granularity, naming the value.
            "BASE" => {
                let value = need()?;
                let (text, _size) = value.split_once(',').unwrap_or((value, ""));
                let address = match parse_link_size(text) {
                    Some(address) => address,
                    None => {
                        return Err(format!("mold-link: /{name}:{value}: invalid number: {text}"));
                    }
                };
                if !(MIN_IMAGE_BASE..=MAX_IMAGE_BASE).contains(&address)
                    || address % MIN_IMAGE_BASE != 0
                {
                    return Err(format!(
                        "mold-link: /{name}:{value}: invalid base address: {text}"
                    ));
                }
                a.base = Some(address);
            }
            // `/ALIGN:<section>[,file]`: the alignment the sections sit on.
            // The number is read the way `/BASE` reads one (`0x` or decimal),
            // and the value after the comma is accepted and ignored -- the
            // measured MSVC (which warns LNK4056 and keeps its file
            // alignment) and the silent `lld-link` agree on ignoring it
            // (`COFF-TEST coff-options-align.sh`, condition 2). A value that
            // is not a number is refused naming it (condition 3); whether it
            // holds the sections, and whether it is a power of two, the
            // placement below says (conditions 4 and 5).
            "ALIGN" => {
                let value = need()?;
                let (text, _file) = value.split_once(',').unwrap_or((value, ""));
                let align = match parse_link_size(text).and_then(|said| u32::try_from(said).ok()) {
                    Some(align) => align,
                    None => {
                        return Err(format!("mold-link: /{name}:{value}: invalid number: {text}"));
                    }
                };
                a.align = Some(align);
            }
            "NOLOGO" => {}
            // `/STACK:<reserve>[,<commit>]` and `/HEAP:<reserve>[,<commit>]`:
            // the sizes the loader reads for the thread stack and the process
            // heap. Measured against `lld-link` (`COFF-TEST coff-headers.sh`):
            // one mention sets both fields of the pair -- a second
            // `/STACK:<reserve>` brings the commit back to the default page
            // even where an earlier mention had asked for another -- a
            // trailing comma counts as unsaid, `commit > reserve` is accepted
            // rather than rebuked, and the numbers are stored as said.
            "STACK" | "HEAP" => {
                let value = need()?;
                let (reserve, commit) = match value.split_once(',') {
                    Some((reserve, commit)) => (reserve, (!commit.is_empty()).then_some(commit)),
                    None => (value, None),
                };
                let bad =
                    |text: &str| Err(format!("mold-link: /{name}:{value}: invalid number: {text}"));
                let reserve = match parse_link_size(reserve) {
                    Some(size) => size,
                    None => return bad(reserve),
                };
                let commit = match commit {
                    Some(text) => match parse_link_size(text) {
                        Some(size) => size,
                        None => return bad(text),
                    },
                    None => DEFAULT_COMMIT,
                };
                let pair = (reserve, commit);
                if name == "STACK" {
                    a.stack = Some(pair);
                } else {
                    a.heap = Some(pair);
                }
            }
            // Both spellings users reach for: link.exe's `/HELP` and `/?,
            // and the `--help` and `--version` of every other tool.
            "HELP" | "?" | "H" | "-HELP" | "-?" => return Ok(Command::Report(usage())),
            "VERSION" | "-VERSION" => return Ok(Command::Report(version())),
            other => {
                return Err(format!("mold-link: /{other}: this option is not supported yet"));
            }
        }
    }

    a.guard = guard.finish();

    if a.inputs.is_empty() {
        return Err("mold-link: no input files".to_owned());
    }
    if a.output.as_os_str().is_empty() {
        if a.output_said {
            // The option was written and said nothing -- `lld-link` would
            // fall back to the default name here, but `link.exe` calls it a
            // missing argument (`LNK1146`), and the two references disagree,
            // so this linker keeps the refusal it has always given
            // (`COFF-TEST option-without-argument.sh`, (b)).
            return Err("mold-link: /OUT:<file> is required".to_owned());
        }
        // A command line that says nothing about the output is not a mistake:
        // measured on `lld-link` (`COFF-TEST option-without-argument.sh`), it
        // takes the first input's file name -- an absolute or relative path
        // answers its last component, a library names the program the same
        // way as an object, and inner dots survive (`a.b.obj` → `a.b.exe`) --
        // drops the last extension, and writes it into the directory the
        // linker runs from: `.dll` for a `/DLL` link, `.exe` otherwise.
        // `link.exe` agrees on the plain case, and this is the call Cargo
        // makes when it runs the linker without `/OUT`.
        let name = a.inputs[0].file_name().unwrap_or_default().to_string_lossy().into_owned();
        let stem = match name.rfind('.') {
            Some(dot) if dot > 0 => &name[..dot],
            _ => &name[..],
        };
        a.output = PathBuf::from(format!("{stem}{}", if a.dll { ".dll" } else { ".exe" }));
    }
    // An unsaid entry point follows the subsystem, as `lld-link` does: measured
    // on the same object holding both, a console link entered at
    // `mainCRTStartup` (exit 42) and a WINDOWS link at `WinMainCRTStartup`
    // (exit 43). The name is then looked for in the libraries like any other,
    // which is how a Cargo command line -- which never says `/ENTRY:` -- links.
    if a.entry.is_none() && !a.dll {
        a.entry = Some(
            match a.subsystem {
                IMAGE_SUBSYSTEM_WINDOWS_GUI => "WinMainCRTStartup",
                _ => "mainCRTStartup",
            }
            .to_owned(),
        );
    }
    // A `/DLL` whose subsystem was not said is a library first: measured on
    // the command line of a Rust proc-macro DLL, which never says
    // `/SUBSYSTEM:`, `lld-link` writes subsystem 2 (段階 FIELD-1A).
    if a.dll && !a.subsystem_given {
        a.subsystem = IMAGE_SUBSYSTEM_WINDOWS_GUI;
    }
    // The one thing a requested incremental link earns, spoken now that the
    // whole command line -- including a cancelling `/INCREMENTAL:NO` -- has
    // been read. The words are `lld-link`'s, measured letter for letter.
    if a.incremental {
        warn_print(
            a.wx,
            "mold-link: warning: ignoring '/incremental' because REF is \
                 enabled; use '/opt:noref' to disable",
        );
    }
    Ok(Command::Link(Box::new(a)))
}

/// The two names of `/ALTERNATENAME:A=B`. An alias with no `=`, or with
/// either half missing, is a mistake in the command line rather than
/// something to guess at.
pub(crate) fn parse_alias(value: &str) -> Result<(String, String), String> {
    let (from, to) = value
        .split_once('=')
        .ok_or_else(|| format!("mold-link: /ALTERNATENAME:{value}: expected OLD=NEW"))?;
    if from.is_empty() || to.is_empty() {
        return Err(format!("mold-link: /ALTERNATENAME:{value}: both names are needed"));
    }
    Ok((unquote(from).to_owned(), unquote(to).to_owned()))
}

/// `/MERGE:.from=.to`: the two section names a merge needs. A directive with
/// one name and no `=` is not a merge anyone meant, so it is refused by name
/// rather than guessed at.
pub(crate) fn parse_merge(value: &str) -> Result<(String, String), String> {
    let (from, to) = value
        .split_once('=')
        .ok_or_else(|| format!("mold-link: /MERGE:{value}: expected FROM=TO"))?;
    if from.is_empty() || to.is_empty() {
        return Err(format!("mold-link: /MERGE:{value}: both section names are needed"));
    }
    Ok((unquote(from).to_owned(), unquote(to).to_owned()))
}

#[derive(Clone, Debug, Hash)]
pub(crate) struct SectionAttributes {
    pub(crate) name: Vec<u8>,
    pub(crate) set_mask: u32,
    pub(crate) clear_mask: u32,
}

pub(crate) fn parse_section_attributes(value: &str) -> Result<SectionAttributes, String> {
    const ACCESS: u32 = IMAGE_SCN_MEM_READ | IMAGE_SCN_MEM_WRITE | IMAGE_SCN_MEM_EXECUTE;
    let invalid = || format!("mold-link: /SECTION:{value}: expected NAME,ATTRIBUTES");
    let (name, letters) = unquote(value).split_once(',').ok_or_else(invalid)?;
    let name = name_base(unquote(name).as_bytes());
    if name.is_empty() || letters.is_empty() {
        return Err(invalid());
    }

    let mut set_mask = 0;
    let mut clear_mask = 0;
    let mut replace_access = false;
    let mut letters = letters.bytes();
    while let Some(letter) = letters.next() {
        let clear = letter == b'!';
        let flag = match if clear { letters.next().ok_or_else(invalid)? } else { letter }
            .to_ascii_uppercase()
        {
            b'R' => IMAGE_SCN_MEM_READ,
            b'W' => IMAGE_SCN_MEM_WRITE,
            b'E' => IMAGE_SCN_MEM_EXECUTE,
            b'S' => IMAGE_SCN_MEM_SHARED,
            b'D' => IMAGE_SCN_MEM_DISCARDABLE,
            b'P' => IMAGE_SCN_MEM_NOT_PAGED,
            b'K' => IMAGE_SCN_MEM_NOT_CACHED,
            letter => {
                return Err(format!(
                    "mold-link: /SECTION:{value}: invalid attribute '{}'",
                    char::from(letter)
                ));
            }
        };
        if clear {
            set_mask &= !flag;
            clear_mask |= flag;
        } else {
            replace_access |= flag & ACCESS != 0;
            set_mask |= flag;
            clear_mask &= !flag;
        }
    }
    if replace_access {
        clear_mask |= ACCESS & !set_mask;
    }
    Ok(SectionAttributes { name: name.to_vec(), set_mask, clear_mask })
}

/// Reads a response file's bytes as text: UTF-16 when it carries a byte-order
/// mark -- which is how `rustc` spells its argument file (measured `ff fe`, one
/// quoted argument per line) -- and UTF-8 otherwise. A byte-order mark is
/// encoding, never part of the first name, and comes off every path; a
/// terminating NUL survives the decode as the character
/// [`split_response`] knows how to drop.
fn decode_response(bytes: &[u8]) -> Result<std::borrow::Cow<'_, str>, String> {
    if bytes.starts_with(&[0xff, 0xfe]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16(&units)
            .map(std::borrow::Cow::Owned)
            .map_err(|err| err.to_string());
    }
    if bytes.starts_with(&[0xfe, 0xff]) {
        let units: Vec<u16> = bytes[2..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
            .collect();
        return String::from_utf16(&units)
            .map(std::borrow::Cow::Owned)
            .map_err(|err| err.to_string());
    }
    let slice = bytes.strip_prefix(&[0xef, 0xbb, 0xbf]).unwrap_or(bytes);
    std::str::from_utf8(slice).map(std::borrow::Cow::Borrowed).map_err(|err| err.to_string())
}
