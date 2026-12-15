//! Overlay bytes past everything the ELF describes are found by seeking back
//! from EOF, so a relayout must keep them last.

mod fixtures;

use fixtures::{assert_runs, copy, ours, out, patch, zig_available};
use formatelf::parser;
use std::fs;
use std::path::Path;

/// A long rpath grows `.dynstr`, which is what forces a relayout.
fn long_rpath() -> String {
    "/nix/store/".to_string() + &"r".repeat(200) + "/lib"
}

#[test]
fn an_overlay_stays_at_the_file_end() {
    if !zig_available() {
        return;
    }
    let overlay = b"SFX-ARCHIVE-PAYLOAD-FOUND-BY-SEEKING-BACK-FROM-EOF";
    let file = copy("exe-nopie-le", "overlay");
    let mut data = fs::read(&file).unwrap();
    data.extend_from_slice(overlay);
    fs::write(&file, &data).unwrap();
    let before = data.len();

    let rpath = long_rpath();
    patch(&file, &["--set-rpath", &rpath]);

    let data = fs::read(&file).unwrap();
    assert!(
        data.ends_with(overlay),
        "the overlay is no longer the last thing in the file"
    );
    assert!(
        data.len() > before,
        "nothing was relaid out, so the test proves nothing"
    );
    assert_eq!(out(ours(), "--print-rpath", &file).trim(), rpath);
    assert_runs(&file);
}

/// Without an overlay the section header table is written last, ending exactly
/// at EOF: the convention the reference patchelf keeps and that its test
/// helper `pad-to-page` relies on.
#[test]
fn a_file_without_an_overlay_puts_the_section_table_last() {
    if !zig_available() {
        return;
    }
    let file = copy("exe-nopie-le", "no-overlay");
    let before = fs::metadata(&file).unwrap().len();

    patch(&file, &["--set-rpath", &long_rpath()]);

    let data = fs::read(&file).unwrap();
    let img = parser::parse(&data).unwrap();
    let end = img.ehdr.shoff + img.shdrs.len() as u64 * u64::from(img.ehdr.shentsize);
    assert_eq!(end, data.len() as u64, "section header table is not last");
    assert!(
        img.ehdr.shoff >= before,
        "section header table at {:#x} landed below the original end {before:#x}",
        img.ehdr.shoff
    );
    assert_runs(&file);
}

/// A PIE (base address 0) has no room below its image for the header layout,
/// so the new data is appended — but the overlay is still written last, the
/// new region and the section header table going in before it, and that
/// keeps holding when a second, larger patch reclaims the region.
#[test]
fn a_pie_with_an_overlay_keeps_it_last() {
    if !zig_available() {
        return;
    }
    let overlay = b"SFX-ARCHIVE-PAYLOAD-AT-THE-END-OF-A-PIE";
    let file = copy("exe-dyn-le", "pie-overlay");
    let mut data = fs::read(&file).unwrap();
    data.extend_from_slice(overlay);
    fs::write(&file, &data).unwrap();
    let before = data.len();

    patch(&file, &["--set-rpath", &long_rpath()]);
    let data = fs::read(&file).unwrap();
    assert!(
        data.ends_with(overlay),
        "the overlay is no longer the last thing in the file"
    );
    assert!(
        data.len() > before,
        "nothing was relaid out, so the test proves nothing"
    );
    assert_eq!(out(ours(), "--print-rpath", &file).trim(), long_rpath());
    let img = parser::parse(&data).unwrap();
    let sht_end = img.ehdr.shoff + img.shdrs.len() as u64 * u64::from(img.ehdr.shentsize);
    assert!(
        sht_end <= (data.len() - overlay.len()) as u64,
        "the section header table overlaps the overlay"
    );
    drop(img);
    assert_runs(&file);

    // A larger patch reclaims the region; the overlay still ends the file.
    let loads = read_loads(&file);
    patch(
        &file,
        &["--set-rpath", &format!("/nix/store/{}", "q".repeat(4000))],
    );
    let data = fs::read(&file).unwrap();
    assert!(data.ends_with(overlay), "overlay lost after re-patching");
    assert_eq!(read_loads(&file), loads, "re-patching stacked a region");
    assert_eq!(
        out(ours(), "--print-rpath", &file).trim(),
        format!("/nix/store/{}", "q".repeat(4000))
    );
    assert_runs(&file);
}

fn read_loads(file: &Path) -> usize {
    parser::parse(&fs::read(file).unwrap())
        .unwrap()
        .phdrs
        .iter()
        .filter(|p| p.p_type == formatelf::ir::pt::LOAD)
        .count()
}
