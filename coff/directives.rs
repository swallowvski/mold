//! Object directives and default library discovery.

use std::collections::{HashMap, HashSet, VecDeque};
use std::hash::Hash;
use std::path::{Path, PathBuf};

use mold_common::fatal;
use xxhash_rust::xxh3;

use crate::cache::DaemonState;
use crate::cmdline::{Args, SectionAttributes, parse_alias, parse_merge, parse_section_attributes};
use crate::exports::{ExportSpec, parse_export_spec};
use crate::resource::{ResourceEntry, ResourceId};

/// A version spelled with dots, compared as numbers: `14.16.27023` is one step
/// newer than `14.9.0`, which a text comparison gets backwards. A name with no
/// leading number (`bin`, `x64`, a stray file) has no key and is not a
/// candidate.
pub(crate) fn version_key(name: &str) -> Vec<u64> {
    let mut parts = Vec::new();
    for part in name.split('.') {
        match part.parse::<u64>() {
            Ok(value) => parts.push(value),
            Err(_) => return Vec::new(),
        }
    }
    parts
}

/// A library the link may reach for without being named as an input: asked
/// for by `/DEFAULTLIB:`, by an archive's directive member, or by a
/// `.drectve` section an object carries.
pub(crate) struct DefaultLibraries {
    /// Names still to open, in the order they were asked for.
    pub(crate) queue: VecDeque<String>,
    /// Names already asked for, folded to lower case: opening a library once
    /// is enough, and a library whose objects ask for itself does not loop.
    /// A trailing `.lib` is not part of the name, because `/DEFAULTLIB:libcmt`
    /// and a directive's `libcmt.lib` are the same library.
    seen: HashSet<String>,
    /// Libraries already opened, by the path they resolved to: two names in
    /// different search directories can lead to one file, and reading it
    /// twice would make every symbol in it a duplicate.
    pub(crate) opened: HashSet<PathBuf>,
    /// Every input file the link has opened, by its canonical path: the same
    /// object named twice -- twice relatively, relatively and absolutely,
    /// through one response file or nested ones -- is read once, because
    /// Windows answers for one file behind those spellings and CMake and
    /// MSBuild do list an object twice (`COFF-TEST duplicate-error.sh`, (1)).
    pub(crate) read_files: HashSet<PathBuf>,
    /// Compiled resources in input order, followed by any command-line manifest.
    pub(crate) resources: Vec<ResourceEntry>,
    /// Directories named by `/LIBPATH:`, searched after the current one.
    pub(crate) paths: Vec<PathBuf>,
    /// True when `LIB` was unset in one-shot mode and installed toolchain dirs
    /// have not yet been discovered; populated lazily on the first lookup miss.
    pub(crate) pending_installed_dirs: bool,
    /// Whether the inputs themselves may ask. `/NODEFAULTLIB` says no; a name
    /// given on the command line still counts, because refusing to link what
    /// the user wrote out loud is not what the option asks for.
    from_objects: bool,
    /// `/ALTERNATENAME:A=B`, keyed by A: the name a request for A is answered
    /// with. The first promise for a name wins, so a file that repeats a
    /// directive cannot change the link by arriving later.
    pub(crate) aliases: HashMap<Vec<u8>, Vec<u8>>,
    /// Libraries the link must not open, folded the same way as `seen`. The
    /// static CRT names the DLL runtime here (`/disallowlib:msvcrt.lib` in
    /// `initializers.obj`), so the choice between the two is made by the
    /// inputs rather than by luck.
    disallowed: HashSet<String>,
    /// Section merges the inputs and the command line asked for, in the order
    /// they were asked for.
    pub(crate) merges: Vec<(Vec<u8>, Vec<u8>)>,
    pub(crate) section_attributes: Vec<SectionAttributes>,
    /// Names a link must ask for even though nothing refers to them, from
    /// `/INCLUDE:` on the command line or in an input's directives.
    pub(crate) forces: Vec<Vec<u8>>,
    /// Exports an object's directives promise. `/EXPORT:` rides in a
    /// `.drectve` section exactly as libraries do, and this is where the
    /// Rust compiler puts the two names a proc-macro DLL gives out -- its
    /// own `/DEF:` file lists no names at all (段階 FIELD-1A).
    pub(crate) exports: Vec<ExportSpec>,
    /// ABI settings and the first input that declared each value.
    fail_if_mismatch: HashMap<String, (String, String)>,
    pub(crate) selection_notices: Option<Vec<String>>,
}

impl DefaultLibraries {
    pub(crate) fn selection_snapshot(&self) -> Self {
        Self {
            queue: self.queue.clone(),
            seen: self.seen.clone(),
            opened: self.opened.clone(),
            read_files: self.read_files.clone(),
            resources: self
                .resources
                .iter()
                .map(|entry| ResourceEntry {
                    res_type: entry.res_type.clone(),
                    name: entry.name.clone(),
                    language: entry.language,
                    data: entry.data.clone(),
                })
                .collect(),
            paths: self.paths.clone(),
            pending_installed_dirs: self.pending_installed_dirs,
            from_objects: self.from_objects,
            aliases: self.aliases.clone(),
            disallowed: self.disallowed.clone(),
            merges: self.merges.clone(),
            section_attributes: self.section_attributes.clone(),
            forces: self.forces.clone(),
            exports: self.exports.clone(),
            fail_if_mismatch: self.fail_if_mismatch.clone(),
            selection_notices: None,
        }
    }

    pub(crate) fn selection_fingerprint(&self) -> u64 {
        fn hash_sorted<T: Ord + Hash>(values: impl IntoIterator<Item = T>, hash: &mut xxh3::Xxh3) {
            let mut values: Vec<_> = values.into_iter().collect();
            values.sort_unstable();
            values.hash(hash);
        }

        let mut hash = xxh3::Xxh3::new();
        self.queue.hash(&mut hash);
        hash_sorted(&self.seen, &mut hash);
        hash_sorted(&self.opened, &mut hash);
        hash_sorted(&self.read_files, &mut hash);
        hash_sorted(&self.aliases, &mut hash);
        hash_sorted(&self.disallowed, &mut hash);
        hash_sorted(&self.fail_if_mismatch, &mut hash);
        self.from_objects.hash(&mut hash);
        self.merges.hash(&mut hash);
        self.section_attributes.hash(&mut hash);
        self.forces.hash(&mut hash);
        self.exports.hash(&mut hash);
        self.resources.len().hash(&mut hash);
        for entry in &self.resources {
            for id in [&entry.res_type, &entry.name] {
                match id {
                    ResourceId::Name(name) => (0u8, name).hash(&mut hash),
                    ResourceId::Id(id) => (1u8, id).hash(&mut hash),
                }
            }
            entry.language.hash(&mut hash);
            entry.data.hash(&mut hash);
        }
        hash.digest()
    }

    fn directive_notice(&mut self, message: String) {
        mold_common::notice!("{message}");
        if let Some(notices) = &mut self.selection_notices {
            notices.push(message);
        }
    }

    #[cfg(test)]
    pub(crate) fn new(args: &Args) -> Self {
        Self::with_daemon(args, None)
    }

    pub(crate) fn with_daemon(args: &Args, daemon: Option<&mut DaemonState>) -> Self {
        let lib_env = std::env::var_os("LIB");
        let mut pending_installed_dirs = false;
        let installed = if lib_env.is_some() {
            Vec::new()
        } else if let Some(daemon) = daemon {
            let x86 = std::env::var_os("ProgramFiles(x86)");
            let native = std::env::var_os("ProgramFiles");
            let dirs = &mut daemon.cached_installed_dirs;
            if dirs.as_ref().is_none_or(|(a, b, _)| *a != x86 || *b != native) {
                *dirs =
                    Some((x86, native, Self::installed_library_dirs(&Self::program_file_roots())));
            }
            dirs.as_ref().unwrap().2.clone()
        } else {
            pending_installed_dirs = true;
            Vec::new()
        };
        let mut me = Self {
            queue: VecDeque::new(),
            seen: HashSet::new(),
            opened: HashSet::new(),
            read_files: HashSet::new(),
            resources: Vec::new(),
            paths: Self::search_dirs(&args.library_paths, lib_env.as_deref(), &installed),
            pending_installed_dirs,
            from_objects: !args.no_default_libs,
            aliases: HashMap::new(),
            disallowed: HashSet::new(),
            merges: Vec::new(),
            section_attributes: Vec::new(),
            forces: Vec::new(),
            exports: Vec::new(),
            fail_if_mismatch: HashMap::new(),
            selection_notices: None,
        };
        for name in &args.include {
            me.force(name.as_bytes());
        }
        // A refusal is recorded before any name is asked for, so the order of
        // `/DISALLOWLIB:` and `/DEFAULTLIB:` on the command line cannot change
        // the link.
        for name in &args.disallow_libs {
            me.disallow(name);
        }
        // `link.exe` and `lld-link` fold the x64 unwind data into `.rdata`, so
        // the reference image has no `.xdata` of its own; the section map, the
        // contributions and the DBI all line up once the same fold is made
        // (段階4-B-xxxv). Explicit `/MERGE:` requests are applied after this.
        me.merges.push((b".xdata".to_vec(), b".rdata".to_vec()));
        // `link.exe` and `lld-link` fold uninitialized data into `.data`; the
        // layout applies a `.bss` fold after every other merge so the zeros sit
        // at the end of whichever section takes them (`mergeSections` in LLVM's
        // `Writer.cpp`, 段階4-B-xxxv).
        me.merges.push((b".bss".to_vec(), b".data".to_vec()));
        // TLS data joins `.data` too. The fold only works because a `.tls`
        // piece is placed at the front of the section that takes it: the loader
        // reads the TLS template from that section's start (段階4-B-xxxv).
        me.merges.push((b".tls".to_vec(), b".data".to_vec()));
        for (from, to) in &args.merge {
            me.merges.push((from.as_bytes().to_vec(), to.as_bytes().to_vec()));
        }
        for (from, to) in &args.aliases {
            me.alias(from.as_bytes(), to.as_bytes());
        }
        for name in &args.default_libs {
            me.ask(name);
        }
        me
    }

    /// Where a library is looked for. `lld-link` was measured on three
    /// settings: with `LIB` unset it finds the CRT and SDK libraries on its
    /// own, with `LIB` set to a directory that holds nothing it fails to find
    /// them, and with `LIB` set to the real directories it finds them without
    /// any `/LIBPATH:`. So `LIB`, when present, joins the search and the
    /// toolchain's own locations are left out; when it is absent, the installed
    /// locations are searched -- which is what a plain shell needs, because
    /// `cargo build` says nothing about where the libraries live.
    ///
    /// `/LIBPATH:` comes first, then `LIB` or the installed locations, and a
    /// directory named twice is searched once: where a name is found must not
    /// depend on how the same directory was written down.
    pub(crate) fn search_dirs(
        library_paths: &[PathBuf],
        lib: Option<&std::ffi::OsStr>,
        installed: &[PathBuf],
    ) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        let mut add = |dir: PathBuf| {
            if !out.iter().any(|held| held == &dir) {
                out.push(dir);
            }
        };
        for dir in library_paths {
            add(dir.clone());
        }
        match lib {
            Some(lib) => {
                for entry in std::env::split_paths(lib) {
                    if !entry.as_os_str().is_empty() {
                        add(entry);
                    }
                }
            }
            None => {
                for dir in installed {
                    add(dir.clone());
                }
            }
        }
        out
    }

    /// The library directories of a toolchain installed the published way.
    /// Measured on this machine: a plain shell has no `LIB`, no
    /// `WindowsSdkDir` and no `VCINSTALLDIR`, and the `VisualStudio\SxS\VS7`
    /// registry key that `lld-link` can read is absent for Visual Studio 18 --
    /// but the libraries are where the published layout says:
    /// `<ProgramFiles(x86)>\Windows Kits\10\Lib\<version>\{ucrt,um}\x64` and
    /// `<ProgramFiles>\Microsoft Visual Studio\<year>\<edition>\VC\Tools\MSVC\
    /// <version>\lib\x64`. Two toolchains are installed here (`14.16.27023` and
    /// `14.50.35717`), so the highest is taken -- compared as dotted numbers,
    /// because `14.9` is older than `14.16` and a text sort says the opposite.
    pub(crate) fn installed_library_dirs(roots: &[PathBuf]) -> Vec<PathBuf> {
        let mut out = Vec::new();
        for root in roots {
            let kits = root.join("Windows Kits").join("10").join("Lib");
            if let Some(version) = Self::highest_directory(&kits) {
                for part in ["ucrt", "um"] {
                    let dir = kits.join(&version).join(part).join("x64");
                    if dir.is_dir() {
                        out.push(dir);
                    }
                }
            }
            let studio = root.join("Microsoft Visual Studio");
            if let Some(dir) = Self::highest_msvc_lib(&studio) {
                out.push(dir);
            }
        }
        out
    }

    /// The roots the installed layout hangs under. The registry is not read:
    /// measured here, it holds no usable Visual Studio key.
    fn program_file_roots() -> Vec<PathBuf> {
        let mut out = Vec::new();
        for name in ["ProgramFiles(x86)", "ProgramFiles"] {
            if let Some(value) = std::env::var_os(name) {
                let path = PathBuf::from(value);
                if path.is_dir() {
                    out.push(path);
                }
            }
        }
        out
    }

    /// The version-like name highest among a directory's entries, compared as
    /// dotted numbers (`14.16.27023` beats `14.9.0`); a tie in version is
    /// broken by the path so the answer does not waver between runs.
    fn highest_directory(parent: &Path) -> Option<String> {
        let mut best: Option<(Vec<u64>, String)> = None;
        let Ok(entries) = std::fs::read_dir(parent) else { return None };
        for entry in entries.flatten() {
            if !entry.path().is_dir() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let key = version_key(&name);
            if key.is_empty() {
                continue;
            }
            if best.as_ref().is_none_or(|(held, _)| &key > held) {
                best = Some((key, name));
            }
        }
        best.map(|(_, name)| name)
    }

    /// `<studio>\<year>\<edition>\VC\Tools\MSVC\<version>\lib\x64`, taking the
    /// highest version across every year and edition installed.
    fn highest_msvc_lib(studio: &Path) -> Option<PathBuf> {
        let mut best: Option<(Vec<u64>, PathBuf)> = None;
        let Ok(years) = std::fs::read_dir(studio) else { return None };
        for year in years.flatten() {
            let year_dir = year.path();
            if !year_dir.is_dir() {
                continue;
            }
            let Ok(editions) = std::fs::read_dir(&year_dir) else { continue };
            for edition in editions.flatten() {
                let tools = edition.path().join("VC").join("Tools").join("MSVC");
                let Some(version) = Self::highest_directory(&tools) else { continue };
                let dir = tools.join(version.clone()).join("lib").join("x64");
                if !dir.is_dir() {
                    continue;
                }
                let key = version_key(&version);
                if best.as_ref().is_none_or(|(held, _)| key > *held) {
                    best = Some((key, dir));
                }
            }
        }
        best.map(|(_, dir)| dir)
    }

    /// The name a library is known by: folded to lower case, without a
    /// trailing `.lib`, because `/DEFAULTLIB:libcmt` and a directive's
    /// `libcmt.lib` name one file.
    pub(crate) fn lib_key(name: &str) -> String {
        let name = name.trim();
        name.rsplit_once('.')
            .map_or(name, |(head, ext)| if ext.eq_ignore_ascii_case("lib") { head } else { name })
            .to_ascii_lowercase()
    }

    /// Records a name the link has to ask for. Asked once is enough: the same
    /// name forced twice would only pull a second definition of it.
    pub(crate) fn force(&mut self, name: &[u8]) {
        if name.is_empty() || self.forces.iter().any(|held| held == name) {
            return;
        }
        self.forces.push(name.to_vec());
    }

    /// Keeps a library from being opened, and drops it if it was already
    /// waiting to be opened.
    pub(crate) fn disallow(&mut self, name: &str) {
        let key = Self::lib_key(name);
        if key.is_empty() {
            return;
        }
        self.disallowed.insert(key.clone());
        self.queue.retain(|waiting| Self::lib_key(waiting) != key);
    }

    /// Records that a library was given as an input, so the search for a
    /// default library of the same name does not open the file a second time.
    /// `lld-link` reads a file once; opening it twice makes every symbol in it
    /// look like a duplicate -- measured with an explicit `libcmt.lib` plus the
    /// CRT's own `/DEFAULTLIB:libcmt`, where we reported one member as defining
    /// a symbol in conflict with itself (段階2).
    pub(crate) fn mark_given(&mut self, path: &Path) {
        let Some(name) = path.file_name() else {
            return;
        };
        let key = Self::lib_key(&name.to_string_lossy());
        if !key.is_empty() {
            self.seen.insert(key);
        }
    }

    /// Records one library to search for.
    pub(crate) fn ask(&mut self, name: &str) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let key = Self::lib_key(name);
        if self.disallowed.contains(&key) {
            return;
        }
        if self.seen.insert(key) {
            self.queue.push_back(name.to_owned());
        }
    }

    /// Promises one name where another is asked for. The first promise for a
    /// name wins, so the link does not depend on which file said it last.
    pub(crate) fn alias(&mut self, from: &[u8], to: &[u8]) {
        if from.is_empty() || to.is_empty() {
            return;
        }
        self.aliases.entry(from.to_vec()).or_insert_with(|| to.to_vec());
    }

    /// The names a request is pointed at, following chains of aliases. A
    /// chain that comes back to a name it has visited stops there: a
    /// directive that means nothing must not spin the link.
    pub(crate) fn aliases_for(&self, name: &[u8]) -> Vec<&[u8]> {
        let mut out = Vec::new();
        let mut seen: HashSet<&[u8]> = HashSet::new();
        seen.insert(name);
        let mut current = name;
        while let Some(target) = self.aliases.get(current) {
            if !seen.insert(target.as_slice()) {
                break;
            }
            out.push(target.as_slice());
            current = target;
        }
        out
    }

    /// Every name that has been promised an answer.
    pub(crate) fn alias_names(&self) -> Vec<&[u8]> {
        self.aliases.keys().map(Vec::as_slice).collect()
    }

    /// Checks ABI settings while preserving the first declaration for diagnostics.
    pub(crate) fn note_fail_if_mismatch(&mut self, label: &str, spec: &str) -> Result<(), String> {
        let Some((key, value)) = spec.split_once('=') else {
            return Ok(());
        };
        match self.fail_if_mismatch.entry(key.to_owned()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((value.to_owned(), label.to_owned()));
            }
            std::collections::hash_map::Entry::Occupied(entry) => {
                let (first_value, first_label) = entry.get();
                if first_value != value {
                    return Err(format!(
                        "mold-link: /FAILIFMISMATCH: mismatch detected for '{key}': value '{first_value}' in {first_label} does not match value '{value}' in {label}"
                    ));
                }
            }
        }
        Ok(())
    }

    /// Reads `link.exe` options from a `.drectve` section or archive directive
    /// member, reporting unrecognized directives instead of silently dropping them.
    pub(crate) fn note_options(&mut self, label: &str, text: &[u8]) {
        let Ok(text) = std::str::from_utf8(text) else {
            self.directive_notice(format!(
                "mold-link: {label}: its linker directives are not valid text"
            ));
            return;
        };
        for option in split_options(text) {
            let (name, value) = match option.split_once(':') {
                Some((name, value)) => (name.to_ascii_uppercase(), Some(value)),
                None => (option.to_ascii_uppercase(), None),
            };
            let name = name.strip_prefix('-').map(|rest| format!("/{rest}")).unwrap_or(name);
            match name.as_str() {
                "/FAILIFMISMATCH" => {
                    if let Some(value) = value
                        && let Err(err) = self.note_fail_if_mismatch(label, unquote(value))
                    {
                        fatal!("{err}");
                    }
                }
                "/DEFAULTLIB" => {
                    if let Some(value) = value.filter(|_| self.from_objects) {
                        self.ask(unquote(value));
                    }
                }
                "/ALTERNATENAME" => {
                    // An alias is a promise about names, not a library chosen
                    // for the program, so `/NODEFAULTLIB` does not silence it.
                    // The pair can be quoted as one token, which is how a
                    // directive with spaces in a name is written.
                    if let Some(value) = value
                        && let Ok((from, to)) = parse_alias(unquote(value))
                    {
                        self.alias(from.as_bytes(), to.as_bytes());
                    }
                }
                "/NODEFAULTLIB" => self.from_objects = false,
                "/DISALLOWLIB" => {
                    // A refusal is about which libraries may be opened at all,
                    // not about who asked, so `/NODEFAULTLIB` does not switch
                    // it off: the static CRT uses it to keep the DLL runtime
                    // out of a static-CRT link.
                    if let Some(value) = value {
                        self.disallow(unquote(value));
                    }
                }
                "/INCLUDE" => {
                    // A forced reference is about what the link asks for, not
                    // about who chooses libraries, so `/NODEFAULTLIB` does not
                    // switch it off.
                    if let Some(value) = value {
                        self.force(unquote(value).as_bytes());
                    }
                }
                "/THROWINGNEW" => {
                    // `libcmt.lib(new_scalar.obj)` carries it. Measured on a
                    // pair of fixtures: the directive alone pulls no member,
                    // and `lld-link` writes the same 1,024-byte image with or
                    // without it, so reading and setting it aside matches what
                    // the reference linker does here. What it is meant to choose
                    // -- the throwing or non-throwing `operator new` -- is asked
                    // by name elsewhere in a real link, so it stays unconfirmed.
                    let _name = value.map(unquote);
                }
                "/GUARDSYM" => {
                    // `/GUARDSYM:<name>,S` names a function the control-flow
                    // guard table describes. The CRT uses it -- `libvcruntime.lib`
                    // carries six, `libucrt.lib` one -- and it is tempting to read
                    // it as a forced reference, but that was measured and is not
                    // what `lld-link` does: with `/GUARDSYM:guardfn,S` in an
                    // object's `.drectve` and a member defining `guardfn` in a
                    // library, lld leaves that member out (`link/tests/guardsym.rs`).
                    // The directive is therefore read and set aside; what the
                    // guard-support members in a real image are pulled by is an
                    // ordinary reference. Emitting the guard table itself is
                    // `/GUARD:CF`, which we do not implement yet.
                    let _name = value.map(unquote);
                }
                "/MERGE" => {
                    if let Some(value) = value {
                        match parse_merge(unquote(value)) {
                            Ok((from, to)) => {
                                self.merges.push((from.into_bytes(), to.into_bytes()))
                            }
                            Err(err) => self.directive_notice(format!("mold-link: {label}: {err}")),
                        }
                    }
                }
                "/SECTION" => match parse_section_attributes(value.unwrap_or_default()) {
                    Ok(attrs) => self.section_attributes.push(attrs),
                    Err(err) => fatal!("{label}: {err}"),
                },
                "/EXPORT" => {
                    // A promise about the image, not a library chosen for
                    // it: `/NODEFAULTLIB` does not silence it, just as it
                    // does not silence `/INCLUDE:`.
                    if let Some(value) = value {
                        match parse_export_spec(unquote(value), false) {
                            Ok(spec) => self.exports.push(spec),
                            Err(err) => self.directive_notice(format!("mold-link: {label}: {err}")),
                        }
                    }
                }
                other => {
                    self.directive_notice(format!(
                        "mold-link: {label}: {other} in a linker directive is ignored"
                    ));
                }
            }
        }
    }

    /// Appends installed Windows Kits / MSVC library directories on first miss.
    pub(crate) fn ensure_installed_dirs(&mut self) -> usize {
        let prev = self.paths.len();
        if self.pending_installed_dirs {
            self.pending_installed_dirs = false;
            for dir in Self::installed_library_dirs(&Self::program_file_roots()) {
                if !self.paths.iter().any(|held| held == &dir) {
                    self.paths.push(dir);
                }
            }
        }
        prev
    }

    /// The file a library name refers to: as given, and with `.lib` added
    /// when it has no extension, in the current directory and then in each
    /// `/LIBPATH:` in the order they were given.
    pub(crate) fn locate(&mut self, name: &str) -> Option<PathBuf> {
        if let Some(found) = locate_in_paths(&self.paths, name) {
            return Some(found);
        }
        if self.pending_installed_dirs {
            let start = self.ensure_installed_dirs();
            return locate_in_dirs(&self.paths[start..], name);
        }
        None
    }
}

fn locate_in_dirs(dirs: &[PathBuf], name: &str) -> Option<PathBuf> {
    let with_lib = Path::new(name).extension().is_none().then(|| format!("{name}.lib"));
    let mut buf = PathBuf::new();
    for dir in dirs {
        buf.clear();
        buf.push(dir);
        buf.push(name);
        if buf.is_file() {
            return Some(buf);
        }
        if let Some(alt) = &with_lib {
            buf.clear();
            buf.push(dir);
            buf.push(alt);
            if buf.is_file() {
                return Some(buf);
            }
        }
    }
    None
}

pub(crate) fn locate_in_paths(search_paths: &[PathBuf], name: &str) -> Option<PathBuf> {
    let with_lib = Path::new(name).extension().is_none().then(|| format!("{name}.lib"));
    let mut buf = PathBuf::new();
    for dir in std::iter::once(Path::new(".")).chain(search_paths.iter().map(PathBuf::as_path)) {
        buf.clear();
        buf.push(dir);
        buf.push(name);
        if buf.is_file() {
            return Some(buf);
        }
        if let Some(alt) = &with_lib {
            buf.clear();
            buf.push(dir);
            buf.push(alt);
            if buf.is_file() {
                return Some(buf);
            }
        }
    }
    None
}

/// Splits a linker-directive string into options: separated by whitespace,
/// with a quoted argument kept together.
pub(crate) fn split_options(text: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i == bytes.len() {
            break;
        }
        let start = i;
        let mut quoted = false;
        while i < bytes.len() && (!bytes[i].is_ascii_whitespace() || quoted) {
            if bytes[i] == b'"' {
                quoted = !quoted;
            }
            i += 1;
        }
        out.push(&text[start..i]);
    }
    out
}

/// The text inside the quotes `/DEFAULTLIB:"libcmt.lib"` puts around a name.
pub(crate) fn unquote(value: &str) -> &str {
    value
        .strip_prefix('"')
        .and_then(|v| v.strip_suffix('"'))
        .or_else(|| value.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
        .unwrap_or(value)
}
