//! Writes small PDBs whose one module carries an `S_ENVBLOCK` in one of several
//! framings, with two different command-line lengths, so the framing rule can
//! be found by comparing which combinations `llvm-pdbutil dump --symbols`
//! accepts. This is the probe that settled 段階4-B-xxx: the same framing walked
//! on one link and not on another, and the difference had to be pinned down.
//!
//!     cargo run -p mold-coff --example try-envblock -- <out-dir>
use mold_coff::pdb::{self, Module, Provenance, S_COMPILE3, S_ENVBLOCK, S_OBJNAME};
use std::path::Path;

fn record(out: &mut Vec<u8>, kind: u16, body: &[u8]) {
    // The length states the kind and the body, and has the form 4k+2 so the
    // record ends on a multiple of four: rounding it the other way could make
    // the length smaller than what was written and truncate the record.
    let mut len = body.len() + 2;
    while len % 4 != 2 {
        len += 1;
    }
    out.extend_from_slice(&(len as u16).to_le_bytes());
    out.extend_from_slice(&kind.to_le_bytes());
    out.extend_from_slice(body);
    out.resize(out.len() + len - 2 - body.len(), 0);
}

/// One framing: `lead` is the number of NUL bytes before the pairs and `tail`
/// the number after them.
fn symbols(lead: usize, tail: usize, cwd: &str, cmd: &str) -> Vec<u8> {
    let mut out = Vec::new();
    let mut body = vec![0, 0, 0, 0];
    body.extend_from_slice(b"try.obj");
    body.push(0);
    record(&mut out, S_OBJNAME, &body);
    let mut body = vec![0u8; 25];
    body.extend_from_slice(b"probe\0\0");
    record(&mut out, S_COMPILE3, &body);
    let mut body = vec![0u8; lead];
    for (name, value) in
        [("cwd", cwd), ("exe", "C:\\bin\\mold-link.exe"), ("pdb", "t.pdb"), ("cmd", cmd)]
    {
        body.extend_from_slice(name.as_bytes());
        body.push(0);
        body.extend_from_slice(value.as_bytes());
        body.push(0);
    }
    // `tail` counts the extra NULs after the last value: one of them is the
    // empty name that ends the run.
    body.extend_from_slice(&[0u8; 2][..tail]);
    record(&mut out, S_ENVBLOCK, &body);
    out
}

fn main() {
    let Some(arg) = std::env::args().nth(1) else {
        eprintln!("usage: try-envblock <out-dir>");
        std::process::exit(2);
    };
    let dir = Path::new(&arg);
    let prov = Provenance { producer: "probe", cwd: "c", exe: "e", pdb: "t.pdb", cmd: "c" };
    let types = pdb::TypeStreams::default();
    // Two command-line lengths: one making the body end on a multiple of four,
    // the other needing two padding bytes.
    let variants: Vec<(&str, usize, usize, String)> = match std::env::var("ENV_SWEEP") {
        // One framing, every command-line length from 12 to 59 bytes: used to
        // find whether a length still breaks the block.
        Ok(_) => (12..60).map(|n| ("sweep", 1usize, 2usize, "x".repeat(n))).collect(),
        Err(_) => [
            ("short", 0, 1, "mold a.obj b.obj".to_owned()),
            ("short", 1, 1, "mold a.obj b.obj".to_owned()),
            ("short", 1, 2, "mold a.obj b.obj".to_owned()),
            ("short", 2, 1, "mold a.obj b.obj".to_owned()),
            ("short", 0, 0, "mold a.obj b.obj".to_owned()),
            ("long", 0, 1, "mold a.obj b.obj c.obj".to_owned()),
            ("long", 1, 1, "mold a.obj b.obj c.obj".to_owned()),
            ("long", 1, 2, "mold a.obj b.obj c.obj".to_owned()),
            ("long", 2, 1, "mold a.obj b.obj c.obj".to_owned()),
            ("long", 0, 0, "mold a.obj b.obj c.obj".to_owned()),
        ]
        .into_iter()
        .collect(),
    };
    for (which, lead, tail, cmd) in variants {
        let cmd = cmd.as_str();
        let name = format!("env-{which}-{lead}-{tail}-{:03}.pdb", cmd.len());
        let path = dir.join(&name);
        let module = Module {
            name: "try.obj",
            obj_name: "try.obj",
            has_debug_info: true,
            contributions: Vec::new(),
            symbols: symbols(lead, tail, "C:\\work", cmd),
            lines: Vec::new(),
            source_file_count: 0,
            source_files: Vec::new(),
            referenced_files: Vec::new(),
        };
        let written = std::fs::write(
            path,
            pdb::build(&[], 1, 0, "t.pdb", vec![module], &[], &prov, &types, &[], &[], &[], None).0,
        );
        if let Err(err) = written {
            eprintln!("{name}: {err}");
            std::process::exit(1);
        }
        println!("wrote {name} (lead {lead}, tail {tail}, cmd {} bytes)", cmd.len());
    }
}
