mod common;

use std::fs;
use std::process::Command;

use common::{link_ours_optioned, run_image, tools, work};

fn append_resource(res: &mut Vec<u8>, kind: u16, name: &[u16], language: u16, data: &[u8]) {
    let start = res.len();
    res.extend_from_slice(&(data.len() as u32).to_le_bytes());
    res.extend_from_slice(&[0; 4]);
    for unit in [0xffff, kind].iter().chain(name) {
        res.extend_from_slice(&unit.to_le_bytes());
    }
    res.resize(res.len().next_multiple_of(4), 0);
    res.extend_from_slice(&[0; 6]);
    res.extend_from_slice(&language.to_le_bytes());
    res.extend_from_slice(&[0; 8]);
    let size = (res.len() - start) as u32;
    res[start + 4..start + 8].copy_from_slice(&size.to_le_bytes());
    res.extend_from_slice(data);
    res.resize(res.len().next_multiple_of(4), 0);
}

fn version_info() -> Vec<u8> {
    let mut data = Vec::new();
    for unit in [92u16, 52, 0].into_iter().chain("VS_VERSION_INFO\0".encode_utf16()) {
        data.extend_from_slice(&unit.to_le_bytes());
    }
    data.resize(40, 0);
    for word in [0xfeef_04bdu32, 0x0001_0000, 0, 0, 0, 0, 0x3f, 0, 0x0004_0004, 1, 0, 0, 0] {
        data.extend_from_slice(&word.to_le_bytes());
    }
    data
}

#[test]
fn compiled_resources_and_manifest_share_a_pe_resource_tree() {
    let Some(tools) = tools() else {
        eprintln!("skipped: no COFF assembler found (set MOLD_COFF_CLANG to clang)");
        return;
    };
    let Some(readobj) = &tools.readobj else {
        eprintln!("skipped: llvm-readobj unavailable (set MOLD_COFF_READOBJ)");
        return;
    };
    let work = work(&tools, "rel32").expect("assemble the rel32 fixtures");
    let mut bytes = Vec::new();
    append_resource(&mut bytes, 0, &[0xffff, 0], 0, &[]);
    append_resource(&mut bytes, 16, &[0xffff, 1], 1033, &version_info());
    let custom_name: Vec<_> = "CUSTOM\0".encode_utf16().collect();
    append_resource(&mut bytes, 10, &custom_name, 1033, b"custom data");
    append_resource(&mut bytes, 24, &[0xffff, 1], 0, b"superseded manifest");

    let res = work.dir.join("input.res");
    fs::write(&res, bytes).unwrap();
    let xml =
        br#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0"></assembly>"#;
    let manifest = work.dir.join("input.manifest");
    fs::write(&manifest, xml).unwrap();
    let manifest_arg = format!("/MANIFESTINPUT:{}", manifest.display());
    let rsp = work.dir.join("resources.rsp");
    fs::write(&rsp, format!("\"{}\"", res.display())).unwrap();
    let rsp_arg = format!("@{}", rsp.display());
    let out = work.dir.join("resources.exe");
    link_ours_optioned(
        &work,
        &out,
        &["/MANIFEST:EMBED", &manifest_arg, &rsp_arg],
        &[&work.object("entry"), &work.object("answer")],
    );

    let reported = Command::new(readobj).arg("--coff-resources").arg(&out).output().unwrap();
    let report = String::from_utf8_lossy(&reported.stdout);
    assert!(reported.status.success(), "{}", String::from_utf8_lossy(&reported.stderr));
    for expected in ["VERSIONINFO", "CUSTOM", "MANIFEST"] {
        assert!(report.contains(expected), "missing {expected}: {report}");
    }
    let image = fs::read(&out).unwrap();
    assert!(image.windows(xml.len()).any(|bytes| bytes == xml));
    let obsolete = b"superseded manifest";
    assert!(!image.windows(obsolete.len()).any(|bytes| bytes == obsolete));
    assert_eq!(run_image(&out), Some(42));
}
