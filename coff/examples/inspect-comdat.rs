//! What a `.lib` or a plain `.obj` says about COMDAT groups: for each member
//! (or the object itself) that defines the name of interest, print the
//! section's group key, its selection kind, and which section it is
//! associative to.
//!
//! A duplicate definition that both `link.exe` and `lld-link` accept is
//! usually one of these, and the answer is in the auxiliary record: whether
//! the object flagged the section as a group at all, and what selection it
//! asked for. A member pulled out of a library with `llvm-ar x` is read here
//! as an object, which is how the two are told apart in practice. Run:
//!
//! ```text
//! cargo run -p mold-coff --example inspect-comdat -- <file.lib|file.obj> [symbol]
//! ```

use std::env;
use std::path::Path;
use std::process::exit;

use mold_coff::{archive, comdat, reader};

fn main() {
    let mut args = env::args().skip(1);
    let (Some(path), name) = (args.next(), args.next().unwrap_or_default()) else {
        eprintln!("usage: inspect-comdat <file.lib|file.obj> [symbol]");
        exit(2);
    };

    let Some(mf) = mold_common::mapped_file::MappedFile::open(Path::new(&path)) else {
        eprintln!("cannot open {path}");
        exit(1);
    };
    let want = name.as_bytes();
    let Ok(archive) = archive::Archive::parse(&path, mf.data()) else {
        // Not an archive: read it as one object, which is what `llvm-ar x`
        // leaves behind.
        match reader::parse(&path, mf.data()) {
            Ok(object) => show(&object),
            Err(err) => {
                eprintln!("{err}");
                exit(1);
            }
        }
        return;
    };
    let objects: Vec<&archive::Member> = archive.objects().collect();
    println!("{}: {} members, {} objects", path, archive.members.len(), objects.len());

    let mut shown = 0;
    let mut matched = 0;
    for member in &objects {
        let Ok(object) = reader::parse(&String::from_utf8_lossy(&member.name), member.data) else {
            continue;
        };
        if !defines(&object, want, &name, &String::from_utf8_lossy(&member.name)) {
            continue;
        }
        matched += 1;
        if shown == 12 {
            continue;
        }
        shown += 1;
        println!("--- {} ---", String::from_utf8_lossy(&member.name));
        show(&object);
    }
    if matched == 0 {
        println!("no object member defines {name:?}");
    }
}

/// Whether this object is the one asked about: by symbol, by section name, or
/// by the name the user typed -- a member of a CRT library is usually named by
/// the user ("the loadcfg member"), and its archive name is a build path
/// ending in that file name.
fn defines(object: &reader::Object<'_>, want: &[u8], name: &str, label: &str) -> bool {
    if want.is_empty() {
        return true;
    }
    object.symbols.iter().any(|s| s.name == want)
        || object.sections.iter().any(|s| s.name.windows(want.len().max(1)).any(|w| w == want))
        || label.contains(name)
}

fn show(object: &reader::Object<'_>) {
    // The directives a member carries: they say what the linker is meant
    // to do for it, and they are where `/ALTERNATENAME` lives.
    for section in object.sections.iter().filter(|s| s.name.starts_with(b".drectve")) {
        println!("  directives: {}", String::from_utf8_lossy(section.contents));
    }
    for (si, section) in object.sections.iter().enumerate() {
        let chars = section.record.characteristics.get();
        let group = comdat::of(object, si, 8);
        let described = match &group {
            Some(g) => format!(
                "group key {:?} selection {} parent {:?}",
                String::from_utf8_lossy(g.key),
                g.selection,
                g.parent
            ),
            None => "no group".to_owned(),
        };
        let symbols: Vec<String> = object
            .symbols
            .iter()
            .filter(|s| s.record.section_number.get() as usize == si + 1)
            .map(|s| format!("{}:{}", s.record.storage_class, String::from_utf8_lossy(s.name)))
            .collect();
        println!(
            "  sec{si} {} chars {chars:#010x} relocs {} | {described} | symbols [{}]",
            String::from_utf8_lossy(section.name),
            section.relocations.len(),
            symbols.join(", ")
        );
    }
}
