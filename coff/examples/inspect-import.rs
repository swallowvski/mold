//! Prints what an import library member actually holds, so the records an
//! import is described by can be seen against a real SDK library:
//!
//! ```text
//! cargo run -p mold-coff --example inspect-import -- \
//!     "C:\Program Files (x86)\Windows Kits\10\Lib\10.0.26100.0\um\x64\kernel32.lib" Sleep
//! ```
use std::env;
use std::fs;

use mold_coff::archive::Archive;

fn main() {
    let mut args = env::args().skip(1);
    let path = args.next().expect("usage: inspect-import <library> [symbol]");
    let want = args.next().unwrap_or_else(|| "Sleep".to_owned());
    let bytes = fs::read(&path).expect("read the library");
    let archive = Archive::parse(&path, &bytes).expect("parse the archive");
    println!(
        "{path}: {} members, {} objects, {} import stubs",
        archive.members.len(),
        archive.objects().count(),
        archive.members.iter().filter(|m| m.is_import).count()
    );

    // The first few members, with their leading bytes, to see what a member
    // begins with when the classifier is unsure.
    for member in archive.members.iter().take(6) {
        let head: Vec<String> = member.data.iter().take(24).map(|b| format!("{b:02x}")).collect();
        println!(
            "  {} is_object={} is_import={} first24: {}",
            String::from_utf8_lossy(&member.name),
            member.is_object,
            member.is_import,
            head.join(" ")
        );
    }

    // What the stubs themselves say. A member that carries an ordinal instead
    // of a name cannot answer a symbol the program asked for by name, so the
    // parsed form -- name, DLL, hint, and whether the name is absent -- is
    // what decides whether such a member can be used at all.
    let needle = want.as_bytes();
    for member in archive.members.iter().filter(|m| m.is_import) {
        if !member.data.windows(needle.len()).any(|w| w == needle)
            && !member.name.windows(needle.len()).any(|w| w == needle)
        {
            continue;
        }
        let label = format!("{path}({})", String::from_utf8_lossy(&member.name));
        match mold_coff::import::parse(&label, member.data) {
            Ok(entry) => println!(
                "  stub {}: name={:?} dll={:?} hint={:#x} by_ordinal={}",
                String::from_utf8_lossy(&member.name),
                String::from_utf8_lossy(entry.name),
                String::from_utf8_lossy(entry.dll),
                entry.hint,
                entry.by_ordinal
            ),
            Err(err) => {
                println!("  stub {}: refused: {err}", String::from_utf8_lossy(&member.name))
            }
        }
    }

    // A hex dump of every member that names the symbol of interest. An
    // import library describes one import per member, and the `__imp_`
    // spelling a program links against is the linker's, not the member's,
    // so the plain name is what to look for.
    // The members a link may take as objects, with the names they define and
    // the names they still need: an SDK library keeps a few real objects
    // beside its import stubs, and those are what a `.idata` section lives in.
    for member in archive.objects() {
        let label = String::from_utf8_lossy(&member.name).into_owned();
        let object = match mold_coff::reader::parse(&label, member.data) {
            Ok(object) => object,
            Err(err) => {
                println!("object {label}: refused: {err}");
                continue;
            }
        };
        let names: Vec<String> = object
            .symbols
            .iter()
            .map(|s| {
                format!(
                    "{}{}:{}",
                    if mold_coff::reader::is_defined(s) { "=" } else { "U" },
                    s.record.storage_class,
                    String::from_utf8_lossy(s.name)
                )
            })
            .collect();
        let sections: Vec<String> = object
            .sections
            .iter()
            .map(|s| format!("{}({})", String::from_utf8_lossy(s.name), s.relocations.len()))
            .collect();
        println!("object {label}: sections [{}]", sections.join(", "));
        println!("  symbols [{}]", names.join(" "));
    }

    let mut shown = 0;
    for member in &archive.members {
        let ascii: String = member
            .data
            .iter()
            .map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' })
            .collect();
        if !mentions(&ascii, &want) {
            continue;
        }
        println!("--- {} ({} bytes) ---", String::from_utf8_lossy(&member.name), member.data.len());
        for (i, chunk) in member.data.chunks(16).enumerate() {
            let hex: Vec<String> = chunk.iter().map(|b| format!("{b:02x}")).collect();
            let text: String = chunk
                .iter()
                .map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' })
                .collect();
            println!("{:08x}  {:<47}  |{text}|", i * 16, hex.join(" "));
        }
        shown += 1;
        if shown == 2 {
            break;
        }
    }
    println!("members naming {want}: {shown}");
}

/// True when `ascii` holds `name` as a whole word: the names are stored with
/// a length and a terminator, so `SleepEx` must not answer for `Sleep`.
fn mentions(ascii: &str, name: &str) -> bool {
    ascii.match_indices(name).any(|(at, _)| {
        let before_ok = at == 0 || !ascii.as_bytes()[at - 1].is_ascii_alphanumeric();
        let end = at + name.len();
        let after_ok = end >= ascii.len() || !ascii.as_bytes()[end].is_ascii_alphanumeric();
        before_ok && after_ok
    })
}
