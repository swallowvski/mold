//! Chromium response-file options must remain quiet under /WX.
mod common;

use common::{run_image, tools, work};
use std::process::Command;

#[test]
fn chromium_flags_write_timestamp_and_dynamic_base() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let work = work(&tools, "rel32").expect("assemble rel32 fixtures");
    for dynamic_base in [true, false] {
        let exe = work.dir.join(format!("chromium-{dynamic_base}.exe"));
        let mut command = Command::new(env!("CARGO_BIN_EXE_mold-link"));
        command.args([
            "/MACHINE:X64",
            "/SUBSYSTEM:CONSOLE",
            "/ENTRY:entry",
            "/NODEFAULTLIB",
            "/WX",
            "/CETCOMPAT",
            "/TIMESTAMP:1793509200",
            "/DYNAMICBASE",
            "/PROFILE",
            "/OPT:ICF",
            "/OPT:NOLLDTAILMERGE",
            "/PDBPAGESIZE:8192",
            r"/PDBSOURCEPATH:o:\fake\prefix",
            "/MANIFESTUAC:no",
            "/IGNORE:4199",
            "/DELAYLOAD:esent.dll",
            "/LLDIGNOREENV",
            "/PREFETCH-INPUTS",
            "--color-diagnostics",
            "/CALL-GRAPH-PROFILE-SORT:no",
        ]);
        if !dynamic_base {
            command.arg("/DYNAMICBASE:NO");
        }
        let output = command
            .arg(format!("/OUT:{}", exe.display()))
            .arg(work.object("entry"))
            .arg(work.object("answer"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert!(output.stderr.is_empty(), "{}", String::from_utf8_lossy(&output.stderr));
        let bytes = std::fs::read(&exe).unwrap();
        let pe = u32::from_le_bytes(bytes[0x3c..0x40].try_into().unwrap()) as usize;
        assert_eq!(u32::from_le_bytes(bytes[pe + 8..pe + 12].try_into().unwrap()), 1793509200);
        let characteristics = u16::from_le_bytes(bytes[pe + 94..pe + 96].try_into().unwrap());
        assert_eq!(characteristics & 0x0040 != 0, dynamic_base);
        assert_eq!(run_image(&exe), Some(42));
    }
}
