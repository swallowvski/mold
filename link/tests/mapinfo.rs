//! `/MAP`: the description the linker writes of what the image holds. The
//! finished image cannot answer who contributed which bytes -- its contents
//! carry relocated addresses, so an outside search for an object's bytes misses
//! every piece with a relocation (measured in 4-A-xix) -- so the map is the
//! comparison a user makes against `lld-link`.
//!
//! Reading the two linkers' lines needs care, and 4-A-xxv measured the cost of
//! not taking it: our names are padded to a fixed column, and when a name is
//! short the padding looks like the separator, so a reader that splits on the
//! gap loses the field it was after. Ours therefore quote the object name; lld
//! puts `lib:member` last with no spaces in it. `origin_of` knows both shapes,
//! and a piece line is told from a public line by its length column.

mod common;

use common::{crt_libs, link_ours_optioned, link_reference_optioned, tools, work};
use std::collections::BTreeMap;
use std::path::Path;

/// A piece count and the bytes those pieces carry.
type Tally = (usize, usize);

/// The object a map line names, in either spelling.
fn origin_of(line: &str) -> Option<String> {
    if let Some(start) = line.find('"') {
        let rest = &line[start + 1..];
        let end = rest.rfind('"')?;
        return Some(rest[..end].to_owned());
    }
    // lld's line ends with `lib:member.obj`.
    let last = line.split_whitespace().last()?;
    Some(match last.split_once(':') {
        Some((_, member)) => member.to_owned(),
        None => last.to_owned(),
    })
}

/// The file name inside the object reference, in either spelling.
fn leaf(origin: &str) -> Option<String> {
    let inside = match origin.rfind('(') {
        Some(at) => origin[at + 1..].trim_end_matches(')'),
        None => origin,
    };
    let leaf = inside.rsplit(['\\', '/']).next().unwrap_or(inside);
    (!leaf.is_empty() && leaf.ends_with(".obj")).then(|| leaf.to_owned())
}

/// Whether a `000…` line describes a piece (its second column is a length)
/// rather than a public symbol.
fn is_piece(line: &str) -> bool {
    line.starts_with(" 000")
        && line.split_whitespace().nth(1).is_some_and(|word| word.ends_with('H'))
}

fn is_public(line: &str) -> bool {
    line.starts_with(" 000") && !is_piece(line)
}

/// The members a map names in its `Publics by Value` block.
fn members(map: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(map).expect("the map file");
    let mut out: Vec<String> = text
        .lines()
        .filter(|line| is_public(line))
        .filter_map(|line| origin_of(line).and_then(|origin| leaf(&origin)))
        .collect();
    out.sort();
    out.dedup();
    out
}

/// The pieces a map lists: the input-section name, the bytes, and the object
/// the line names (ours names every piece; lld's map does not, so its pieces
/// come back without one).
fn pieces(map: &Path) -> Vec<(String, usize, Option<String>)> {
    let text = std::fs::read_to_string(map).expect("the map file");
    text.lines()
        .filter(|line| is_piece(line))
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let _start = words.next()?;
            let length = words.next()?.trim_end_matches('H');
            let name = words.next()?.to_owned();
            let origin = origin_of(line).filter(|_| line.contains('"'));
            Some((name, usize::from_str_radix(length, 16).ok()?, origin))
        })
        .collect()
}

/// The pieces a map lists, counted by the input-section name they carry.
/// `lld-link`'s map already writes them that way -- one line per name holding
/// the total of every piece sharing it -- while ours lists each piece, so
/// aggregating ours is what makes the two comparable (4-A-xxvi, 4-A-xxvii).
fn tally(map: &Path) -> BTreeMap<String, Tally> {
    let mut by_name = BTreeMap::new();
    for (name, length, _) in pieces(map) {
        let entry = by_name.entry(name).or_insert((0_usize, 0_usize));
        entry.0 += 1;
        entry.1 += length;
    }
    by_name
}

/// Our pieces, counted by the object they came from.
fn by_object(map: &Path) -> BTreeMap<String, Tally> {
    let mut out: BTreeMap<String, Tally> = BTreeMap::new();
    for (_, length, origin) in pieces(map) {
        let Some(member) = origin.and_then(|origin| leaf(&origin)) else { continue };
        let entry = out.entry(member).or_insert((0_usize, 0_usize));
        entry.0 += 1;
        entry.1 += length;
    }
    out
}

#[test]
fn a_folded_name_shows_up_at_its_survivor() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(work) = work(&tools, "icf") else {
        eprintln!("skipped: the ICF fixtures could not be assembled");
        return;
    };
    let (entry, a, b) = (work.object("entry"), work.object("a"), work.object("b"));
    let inputs: Vec<&Path> = vec![entry.as_path(), a.as_path(), b.as_path()];
    let out = work.dir.join("folded.exe");
    link_ours_optioned(&work, &out, &["/OPT:ICF", "/MAP"], &inputs);
    let text = std::fs::read_to_string(work.dir.join("folded.map")).expect("the map");

    // The address column of the public line that names `needle`, if any.
    let address_of = |needle: &str| -> Option<String> {
        text.lines()
            .find(|line| is_public(line) && line.contains(needle))
            .map(|line| line.split_whitespace().next().unwrap_or_default().to_owned())
    };
    let twin = address_of("?twin@@YAHXZ").expect("the map lost the surviving twin");
    let mirror =
        address_of("?mirror@@YAHXZ").expect("the map does not name the copy that folded away");
    assert_eq!(twin, mirror, "lld lists both names at one address; ours does not:\n{text}");

    // The folded line names the losing object, the way lld's does (its own
    // map measured in 段階MAP-FOLD: `?mirror@@YAHXZ … b.obj`).
    let folded_line =
        text.lines().find(|line| is_public(line) && line.contains("?mirror")).unwrap();
    let origin = origin_of(folded_line).expect("the folded line names no object");
    assert_eq!(leaf(&origin).as_deref(), Some("b.obj"), "the folded line names {origin}");

    // Survivor first: the order lld's map shows at the shared address.
    let first = text
        .lines()
        .filter(|line| is_public(line) && (line.contains("?mirror") || line.contains("?twin")))
        .next()
        .unwrap();
    assert!(first.contains("?twin"), "lld lists the survivor before the folded name:\n{text}");
}

#[test]
fn the_map_names_the_inputs_the_image_is_made_of() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some((msvc, ucrt, um)) = crt_libs() else {
        eprintln!("skipped: no Visual Studio or Windows SDK libraries found");
        return;
    };
    let Some(work) = work(&tools, "crt") else {
        eprintln!("skipped: the CRT fixtures could not be assembled");
        return;
    };
    let out = work.dir.join("mapped.exe");
    let mut paths: Vec<std::path::PathBuf> = vec![work.object("main"), work.object("helper")];
    paths.extend([
        msvc.join("libcmt.lib"),
        msvc.join("libvcruntime.lib"),
        msvc.join("oldnames.lib"),
        ucrt.join("libucrt.lib"),
        um.join("kernel32.lib"),
    ]);
    let inputs: Vec<&std::path::Path> = paths.iter().map(std::path::PathBuf::as_path).collect();

    // `/MAP` with no name means the output name with a `.map` extension.
    link_ours_optioned(&work, &out, &["/ENTRY:mainCRTStartup", "/MAP"], &inputs);
    let default_name = work.dir.join("mapped.map");
    assert!(default_name.exists(), "/MAP wrote no map next to the image");
    let text = std::fs::read_to_string(&default_name).expect("the map");
    assert!(text.contains(" Start         Length     Name"), "{text}");
    assert!(text.contains("Publics by Value"), "{text}");

    // Every piece the map lists is accounted for in the image, and the pieces
    // are named with the object they came from.
    let image = std::fs::read(&out).expect("the image");
    let listed = pieces(&default_name);
    assert!(!listed.is_empty(), "the map names no piece: {text}");
    let named: usize = listed.iter().map(|(_, length, _)| length).sum();
    assert!(
        named <= image.len(),
        "the map adds up to {named} bytes, more than the {} byte image",
        image.len()
    );
    let ours = members(&default_name);
    assert!(
        ours.iter().any(|m| m == "exe_main.obj"),
        "our map does not name the CRT's startup member"
    );
    assert!(
        ours.iter().any(|m| m == "argv_mode.obj"),
        "our map does not name argv_mode.obj, which answers _get_startup_argv_mode"
    );

    // The comparison with the reference linker, printed rather than asserted:
    // the two linkers may decide differently about a member, and this is how
    // that shows up with both files read the same way.
    let reference = work.dir.join("lld.exe");
    if !link_reference_optioned(
        &tools,
        &work,
        &reference,
        &["/ENTRY:mainCRTStartup", "/MAP"],
        &inputs,
    ) {
        return;
    }
    let lld_map = work.dir.join("lld.map");
    if !lld_map.exists() {
        eprintln!("lld wrote no map next to {}", reference.display());
        return;
    }
    let theirs = members(&lld_map);
    let only_ours: Vec<&String> = ours.iter().filter(|m| !theirs.contains(m)).collect();
    let only_theirs: Vec<&String> = theirs.iter().filter(|m| !ours.contains(m)).collect();
    eprintln!(
        "maps name {} members of ours and {} of lld's; only ours {}, only lld's {}",
        ours.len(),
        theirs.len(),
        only_ours.len(),
        only_theirs.len()
    );
    for name in only_ours.iter().take(12) {
        eprintln!("  only ours: {name}");
    }
    for name in only_theirs.iter().take(12) {
        eprintln!("  only lld's: {name}");
    }

    let ours_pieces = tally(&default_name);
    let their_pieces = tally(&lld_map);
    let mut names: Vec<&String> = ours_pieces.keys().chain(their_pieces.keys()).collect();
    names.sort();
    names.dedup();
    let mut rows: Vec<(String, Tally, Tally)> = names
        .iter()
        .map(|name| {
            (
                (*name).clone(),
                ours_pieces.get(*name).copied().unwrap_or((0, 0)),
                their_pieces.get(*name).copied().unwrap_or((0, 0)),
            )
        })
        .collect();
    rows.sort_by_key(|row| row.1.1.saturating_sub(row.2.1));
    rows.reverse();
    eprintln!("pieces by input-section name (count / bytes), the ten largest gaps:");
    for (name, (o_count, o_bytes), (t_count, t_bytes)) in rows.iter().take(10) {
        eprintln!(
            "  {name:<16} ours {o_count:>4} / {o_bytes:>7}   lld {t_count:>4} / {t_bytes:>7}"
        );
    }

    // Which of our objects carry those bytes, and how many publics lld names
    // for the same member: the split between "both took it, we kept more of
    // it", "only we took it", and "only lld took it" (4-A-xxviii).
    let ours_by_object = by_object(&default_name);
    let mut by_bytes: Vec<(&String, &Tally)> = ours_by_object.iter().collect();
    by_bytes.sort_by_key(|(_, tally)| std::cmp::Reverse(tally.1));
    // How many public symbols each linker's map names for that member: the
    // two counts sit side by side so a member both took, and a member only one
    // took, are told apart (4-A-xxviii).
    let publics = |map: &Path| -> BTreeMap<String, usize> {
        let text = std::fs::read_to_string(map).expect("the map");
        let mut counts: BTreeMap<String, usize> = BTreeMap::new();
        for line in text.lines().filter(|line| is_public(line)) {
            if let Some(member) = origin_of(line).and_then(|origin| leaf(&origin)) {
                *counts.entry(member).or_insert(0) += 1;
            }
        }
        counts
    };
    let our_publics = publics(&default_name);
    let lld_publics = publics(&lld_map);
    eprintln!("our pieces by object, the fifteen largest, against public counts:");
    for (member, (count, bytes)) in by_bytes.iter().take(15) {
        let ours = our_publics.get(*member).copied().unwrap_or(0);
        let theirs = lld_publics.get(*member).copied().unwrap_or(0);
        eprintln!(
            "  {member:<32} {count:>4} pieces / {bytes:>7} bytes   ours {ours:>4} publics   lld {theirs:>4} publics"
        );
    }
}
