//! Overlay bytes past everything the ELF describes are found by seeking back
//! from EOF, so a relayout must keep them last.

mod fixtures;

use fixtures::{assert_runs, copy, ours, out, patch, zig_available};
use formatelf::parser;
use std::fs;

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
