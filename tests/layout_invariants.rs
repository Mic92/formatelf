//! Layout invariants of a relaid-out file, checked on real fixtures:
//!
//! * the output's size tracks the data added, not the virtual span between the
//!   input's segments (a 256 MiB `.bss` must not cost 256 MiB of file);
//! * the program header table stays behind the ELF header, inside the first
//!   `PT_LOAD` — where binutils expects it, so `strip`/`objcopy` keep working;
//! * every loadable section lies in a `PT_LOAD`, at the same distance from its
//!   segment's start in the file as in memory, and segments stay page-congruent;
//! * the section header table ends exactly at EOF;
//! * re-patching reuses the earlier region instead of stacking another;
//! * an executable's header LOAD sits one page below the original image and is
//!   grown in place on later runs;
//! * hostile headers (a `p_align` of 2^30) cannot blow the output up, and a
//!   refused relayout leaves no temporary file behind;
//! * growing only the program header table (e.g. `--set-execstack`) rewrites
//!   the file in place rather than adding an empty segment.
//!
//! The binutils checks need `strip`/`objcopy` for the fixtures' architecture
//! (`x86_64`), so they skip on other hosts and when the tools are absent.
//! The header surgery below assumes the ELF64 little-endian layout of the
//! fixtures.

mod fixtures;

use fixtures::{assert_runs, copy, copy_from, ours, patch, samples, zig_available};
use formatelf::ir::{pf, pt, shf, sht};
use formatelf::parser;
use std::path::Path;
use std::process::Command;

fn long_rpath(n: usize) -> String {
    format!("/nix/store/{}-glibc/lib", "x".repeat(n))
}

fn read(file: &Path) -> formatelf::ir::ElfImage<'static> {
    // Leak the buffer: the image borrows it, and the test only inspects.
    let data: &'static [u8] = Box::leak(std::fs::read(file).unwrap().into_boxed_slice());
    parser::parse(data).unwrap()
}

fn loads<'a>(img: &'a formatelf::ir::ElfImage<'_>) -> Vec<&'a formatelf::ir::Phdr> {
    img.phdrs.iter().filter(|p| p.p_type == pt::LOAD).collect()
}

/// Every loadable section lies inside one `PT_LOAD`, at the same offset from
/// the segment's start in the file as in memory; the segment that holds it is
/// page-congruent. binutils re-derives a section's address from exactly this
/// relation and rejects (or silently moves) anything else.
fn assert_sections_match_segments(file: &Path) {
    let img = read(file);
    for (i, s) in img.shdrs.iter().enumerate() {
        // TLS sections are addressed relative to the thread pointer, not
        // mapped at `sh_addr` (`.tbss` even sits below its template).
        if s.flags & shf::ALLOC == 0 || s.flags & shf::TLS != 0 {
            continue;
        }
        let name = img.section_name(i).unwrap_or("?");
        let inside = loads(&img).into_iter().any(|p| {
            s.addr >= p.vaddr
                && s.addr + s.size <= p.vaddr + p.memsz
                && (s.sh_type == sht::NOBITS || s.addr - p.vaddr == s.offset - p.offset)
        });
        assert!(
            inside,
            "{name} is not mapped by a PT_LOAD at its file position"
        );
    }
    for p in loads(&img) {
        let m = p.align.max(1);
        assert_eq!(p.vaddr % m, p.offset % m, "LOAD {p:?} is not congruent");
    }
}

/// The table sits right behind the ELF header, inside the lowest `PT_LOAD`,
/// and `PT_PHDR` describes it.
fn assert_table_behind_elf_header(file: &Path) {
    let img = read(file);
    let ehsize = u64::from(img.ehdr.ehsize);
    assert_eq!(img.ehdr.phoff, ehsize, "program header table moved");
    let end = ehsize + img.phdrs.len() as u64 * u64::from(img.ehdr.phentsize);
    let first = loads(&img)
        .into_iter()
        .min_by_key(|p| p.offset)
        .expect("a PT_LOAD");
    assert!(
        first.offset == 0 && end <= first.filesz,
        "program header table {ehsize:#x}..{end:#x} not in the first LOAD {first:?}"
    );
    if let Some(phdr) = img.phdrs.iter().find(|p| p.p_type == pt::PHDR) {
        assert_eq!(phdr.offset, ehsize);
        assert_eq!(phdr.vaddr, first.vaddr + ehsize);
    }
}

fn assert_section_headers_end_at_eof(file: &Path) {
    let img = read(file);
    let size = std::fs::metadata(file).unwrap().len();
    let end = img.ehdr.shoff + img.shdrs.len() as u64 * u64::from(img.ehdr.shentsize);
    assert_eq!(end, size, "section header table does not end at EOF");
}

/// Whether binutils for the fixtures' architecture is available: a distro
/// `strip` only knows its own target.
fn binutils_available() -> bool {
    cfg!(target_arch = "x86_64")
        && Command::new("strip")
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
}

/// Run binutils on a patched file the way a distro build would, and demand a
/// clean run: BFD's layout warnings ("lma adjusted", "can't be allocated in
/// segment", "not in segment") all mean it is rewriting our layout.
fn assert_binutils_accepts(file: &Path) {
    if !binutils_available() {
        eprintln!("skipping: no binutils for the fixtures' architecture");
        return;
    }
    for (tool, args) in [
        ("strip", vec![]),
        ("strip", vec!["-S"]),
        ("objcopy", vec!["--add-section", ".extra=/etc/hostname"]),
    ] {
        let out = file.with_extension(format!(
            "{}.{}",
            file.extension().unwrap_or_default().to_string_lossy(),
            tool
        ));
        std::fs::copy(file, &out).unwrap();
        let r = Command::new(tool).args(&args).arg(&out).output().unwrap();
        let stderr = String::from_utf8_lossy(&r.stderr);
        assert!(
            r.status.success() && stderr.is_empty(),
            "{tool} {args:?} rejected the layout: rc={:?} {stderr}",
            r.status
        );
        assert_runs(&out);
        assert_section_headers_end_at_eof(&out);
    }
}

#[test]
fn output_size_ignores_the_bss() {
    if !zig_available() {
        return;
    }
    let file = copy("exe-bigbss-le", "bigbss");
    let before = std::fs::metadata(&file).unwrap().len();
    let rpath = long_rpath(200);
    patch(&file, &["--set-rpath", &rpath]);
    let after = std::fs::metadata(&file).unwrap().len();
    assert!(
        after < before + rpath.len() as u64 + 3 * 0x1000,
        "output grew from {before} to {after} bytes for a {}-byte rpath: \
         the 256 MiB .bss leaked into the file",
        rpath.len()
    );
    assert_section_headers_end_at_eof(&file);
    assert_table_behind_elf_header(&file);
    assert_sections_match_segments(&file);
    assert_runs(&file);
}

#[test]
fn pie_relayout_keeps_binutils_happy() {
    if !zig_available() {
        return;
    }
    let file = copy("exe-dyn-le", "invariants-pie");
    patch(&file, &["--set-rpath", &long_rpath(120)]);
    assert_table_behind_elf_header(&file);
    assert_section_headers_end_at_eof(&file);
    assert_sections_match_segments(&file);
    assert_binutils_accepts(&file);
}

#[test]
fn exec_relayout_keeps_binutils_happy() {
    if !zig_available() {
        return;
    }
    let file = copy("exe-nopie-le", "invariants-exec");
    patch(&file, &["--set-rpath", &long_rpath(120)]);
    assert_table_behind_elf_header(&file);
    assert_section_headers_end_at_eof(&file);
    assert_sections_match_segments(&file);
    assert_binutils_accepts(&file);
}

/// The header LOAD goes exactly one page below the image, and later growth is
/// absorbed by it rather than by another segment or another page.
#[test]
fn executable_header_load_grows_in_place() {
    if !zig_available() {
        return;
    }
    let file = copy("exe-nopie-le", "invariants-header");
    let page = formatelf::ir::page_size(read(&file).ehdr.machine);
    let original = loads(&read(&file))
        .into_iter()
        .min_by_key(|p| p.vaddr)
        .unwrap()
        .vaddr;

    patch(&file, &["--set-rpath", &long_rpath(800)]);
    let img = read(&file);
    let first = loads(&img).into_iter().min_by_key(|p| p.vaddr).unwrap();
    assert_eq!(
        first.vaddr,
        original - page,
        "header LOAD is not one page below"
    );
    assert_eq!(first.offset, 0);
    assert!(
        first.flags & pf::X == 0,
        "header LOAD must not be executable"
    );
    let count = loads(&img).len();
    drop(img);

    // Two more rounds of growth stay within the header LOAD's pages.
    for n in [850, 900] {
        patch(&file, &["--set-rpath", &long_rpath(n)]);
        let img = read(&file);
        assert_eq!(
            loads(&img).len(),
            count,
            "re-patching added a PT_LOAD for a {n}-byte rpath"
        );
        let first = loads(&img).into_iter().min_by_key(|p| p.vaddr).unwrap();
        assert_eq!(first.vaddr, original - page);
    }
    assert_table_behind_elf_header(&file);
    assert_section_headers_end_at_eof(&file);
    assert_runs(&file);
    assert_binutils_accepts(&file);
}

/// Re-patching an executable whose header LOAD has no room shifts the file by
/// a page and grows the header LOAD downwards, as the reference does.
#[test]
fn executable_header_load_grows_downwards_when_full() {
    if !zig_available() {
        return;
    }
    let file = copy("exe-nopie-le", "invariants-header-grow");
    let page = formatelf::ir::page_size(read(&file).ehdr.machine);
    patch(&file, &["--set-rpath", &long_rpath(800)]);
    let before = loads(&read(&file))
        .into_iter()
        .min_by_key(|p| p.vaddr)
        .unwrap()
        .vaddr;
    patch(&file, &["--set-rpath", &long_rpath(0x3000)]);
    let img = read(&file);
    let first = loads(&img).into_iter().min_by_key(|p| p.vaddr).unwrap();
    assert!(
        first.vaddr < before,
        "a {}-byte header LOAD did not grow downwards",
        0x3000
    );
    assert_eq!(before - first.vaddr, page * ((before - first.vaddr) / page));
    assert_runs(&file);
    assert_binutils_accepts(&file);
}

fn out(file: &Path, op: &str) -> String {
    fixtures::out(ours(), op, file)
}

/// Growing a library's `.dynstr` and an executable's header LOAD repeatedly
/// must not stack regions.
#[test]
fn repatching_reuses_the_region() {
    if !zig_available() {
        return;
    }
    for (fixture, tag) in [("exe-dyn-le", "reuse-pie"), ("exe-nopie-le", "reuse-exec")] {
        let file = copy(fixture, tag);
        patch(&file, &["--set-rpath", &long_rpath(100)]);
        let count = loads(&read(&file)).len();
        for n in [200, 150, 400, 400] {
            patch(&file, &["--set-rpath", &long_rpath(n)]);
            let img = read(&file);
            assert_eq!(loads(&img).len(), count, "{fixture}: LOAD count changed");
            drop(img);
            assert_eq!(out(&file, "--print-rpath").trim(), long_rpath(n));
            assert_section_headers_end_at_eof(&file);
        }
        assert_runs(&file);
    }
}

/// Stripping a file packs its segments right behind the header; the next
/// relayout must still find room (gap report R6's strip-gap-rewrite scenario).
#[test]
fn relayout_after_strip() {
    if !zig_available() || !binutils_available() {
        return;
    }
    let file = copy("exe-nopie-le", "invariants-stripped");
    patch(&file, &["--set-rpath", &long_rpath(800)]);
    let status = Command::new("strip").arg(&file).status().unwrap();
    assert!(status.success());
    patch(&file, &["--set-rpath", &long_rpath(0x3000)]);
    assert_table_behind_elf_header(&file);
    assert_section_headers_end_at_eof(&file);
    assert_sections_match_segments(&file);
    assert_runs(&file);
}

/// Every fixture (32/64-bit, both endiannesses, MIPS) survives a growing
/// relayout with the invariants intact and its dynamic info readable back.
#[test]
fn every_fixture_relayout_is_consistent() {
    if !zig_available() {
        return;
    }
    for (n, src) in samples().into_iter().enumerate() {
        let data = std::fs::read(&src).unwrap();
        let img = parser::parse(&data).unwrap();
        // Static binaries and the relocatable object have nothing to relayout.
        if !img.has_dynamic()
            || (img.ehdr.e_type != formatelf::ir::et::EXEC
                && img.ehdr.e_type != formatelf::ir::et::DYN)
        {
            continue;
        }
        let file = copy_from(&src, &format!("invariants-{n}"));
        let rpath = long_rpath(150);
        patch(&file, &["--set-rpath", &rpath]);
        assert_eq!(
            out(&file, "--print-rpath").trim(),
            rpath,
            "{}",
            src.display()
        );
        let img = read(&file);
        formatelf::verify::run(&img, std::fs::metadata(&file).unwrap().len())
            .unwrap_or_else(|e| panic!("{}: {e}", src.display()));
        drop(img);
        assert_table_behind_elf_header(&file);
        assert_section_headers_end_at_eof(&file);
        assert_sections_match_segments(&file);
    }
}

/// A library's interpreter, symbol table and hash table move along with its
/// string table (the reference's relocation set), and the segments pointing at
/// them follow.
#[test]
fn segments_follow_their_sections() {
    if !zig_available() {
        return;
    }
    let file = copy("exe-dyn-le", "invariants-follow");
    patch(&file, &["--set-rpath", &long_rpath(120)]);
    let img = read(&file);
    let interp = img.find_section(".interp").unwrap();
    let s = &img.shdrs[interp];
    let seg = img.phdrs.iter().find(|p| p.p_type == pt::INTERP).unwrap();
    assert_eq!(
        (seg.offset, seg.vaddr, seg.filesz),
        (s.offset, s.addr, s.size)
    );
    // .dynstr is no longer in the first LOAD, but DT_STRTAB found it.
    let dynstr = img.find_section(".dynstr").unwrap();
    let strtab = img
        .dynamic
        .iter()
        .find(|d| d.tag == formatelf::ir::dt::STRTAB)
        .unwrap()
        .val;
    assert_eq!(strtab, img.shdrs[dynstr].addr);
}

/// Byte offset of program header `idx` in an ELF64 little-endian file.
fn phdr_at(img: &formatelf::ir::ElfImage<'_>, idx: usize) -> usize {
    usize::try_from(img.ehdr.phoff).unwrap() + idx * usize::from(img.ehdr.phentsize)
}

/// Overwrite the `p_align` of program header `idx` (ELF64 little-endian).
fn set_align(data: &mut [u8], at: usize, v: u64) {
    data[at + 48..at + 56].copy_from_slice(&v.to_le_bytes());
}

/// Overwrite the `p_flags` of program header `idx`.
fn set_flags(data: &mut [u8], at: usize, flags: u32) {
    data[at + 4..at + 8].copy_from_slice(&flags.to_le_bytes());
}

/// Delete every program header but the ones listed in `keep` (their current
/// indices), in place: the survivors move up within the table and `e_phnum`
/// shrinks, leaving the rest of the file (and the dead bytes behind the table)
/// untouched — what a post-processor editing headers in place would do.
fn drop_phdrs(data: &mut [u8], phoff: usize, entsize: usize, keep: &[usize]) {
    for (j, &i) in keep.iter().enumerate() {
        let src = data[phoff + i * entsize..phoff + (i + 1) * entsize].to_vec();
        data[phoff + j * entsize..phoff + (j + 1) * entsize].copy_from_slice(&src);
    }
    data[56..58].copy_from_slice(&u16::try_from(keep.len()).unwrap().to_le_bytes());
}

/// A `PT_LOAD` claiming an absurd alignment must not drive the appended
/// region's placement: the output stays in proportion and the new LOAD gets
/// the page size, as with the reference implementation.
#[test]
fn huge_load_alignment_is_ignored() {
    if !zig_available() {
        return;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("invariants-bad-align");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bin");
    for bad in [1 << 30, 1 << 32, 1 << 63] {
        std::fs::copy(fixtures::sample("exe-dyn-le"), &file).unwrap();
        let mut data = std::fs::read(&file).unwrap();
        let img = parser::parse(&data).unwrap();
        let load = img.phdrs.iter().position(|p| p.p_type == pt::LOAD).unwrap();
        let page = formatelf::ir::page_size(img.ehdr.machine);
        let at = phdr_at(&img, load);
        drop(img);
        set_align(&mut data, at, bad);
        std::fs::write(&file, &data).unwrap();
        let before = data.len() as u64;

        let rpath = long_rpath(300);
        let st = Command::new(ours())
            .args(["--set-rpath", &rpath])
            .arg(&file)
            .status()
            .unwrap();
        assert!(st.success(), "p_align {bad:#x}: patch failed");
        let after = std::fs::metadata(&file).unwrap().len();
        assert!(
            after < before + rpath.len() as u64 + 64 * 0x1000,
            "p_align {bad:#x}: output grew from {before} to {after}"
        );
        let img = read(&file);
        let new_load = loads(&img).into_iter().max_by_key(|p| p.offset).unwrap();
        assert_eq!(new_load.align, page, "p_align {bad:#x}: new LOAD alignment");
        drop(img);
        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(
            entries,
            vec![std::ffi::OsString::from("bin")],
            "p_align {bad:#x}: temporary file left behind"
        );
        assert_runs(&file);
    }
}

/// A relayout the engine refuses must leave the input untouched and create no
/// temporary file. The trigger here is the verifier: a writable+executable
/// `PT_LOAD` is rejected before anything is written.
#[test]
fn refused_relayout_leaves_no_temp_file() {
    if !zig_available() {
        return;
    }
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("invariants-refused");
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("bin");
    std::fs::copy(fixtures::sample("exe-dyn-le"), &file).unwrap();

    let mut data = std::fs::read(&file).unwrap();
    let img = parser::parse(&data).unwrap();
    let text = img
        .phdrs
        .iter()
        .position(|p| p.p_type == pt::LOAD && p.flags & pf::X != 0)
        .unwrap();
    let at = phdr_at(&img, text);
    drop(img);
    set_flags(&mut data, at, pf::R | pf::W | pf::X);
    std::fs::write(&file, &data).unwrap();

    let out = Command::new(ours())
        .args(["--set-rpath", "/x"])
        .arg(&file)
        .output()
        .unwrap();
    assert!(!out.status.success(), "a W+X LOAD must be refused");
    assert_eq!(std::fs::read(&file).unwrap(), data, "input was modified");
    let entries: Vec<_> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(
        entries,
        vec![std::ffi::OsString::from("bin")],
        "temporary file left behind"
    );
}

/// Growing only the program header table (`--set-execstack` adding
/// `PT_GNU_STACK` where a post-processor deleted it) fits behind the dead
/// entries: the file is rewritten in place, with no empty segment appended.
#[test]
fn table_growth_alone_adds_no_segment() {
    if !zig_available() {
        return;
    }
    let file = copy("exe-dyn-le", "table-only");
    let mut data = std::fs::read(&file).unwrap();
    let img = parser::parse(&data).unwrap();
    assert!(
        img.phdrs.iter().any(|p| p.p_type == pt::GNU_STACK),
        "fixture has PT_GNU_STACK to drop"
    );
    let loads_before = loads(&img).len();
    let keep: Vec<usize> = (0..img.phdrs.len())
        .filter(|&i| !matches!(img.phdrs[i].p_type, pt::GNU_STACK | pt::NOTE | pt::NULL))
        .collect();
    let (phoff, entsize) = (
        usize::try_from(img.ehdr.phoff).unwrap(),
        usize::from(img.ehdr.phentsize),
    );
    drop(img);
    drop_phdrs(&mut data, phoff, entsize, &keep);
    std::fs::write(&file, &data).unwrap();
    let size = data.len() as u64;

    patch(&file, &["--set-execstack"]);
    assert_eq!(out(&file, "--print-execstack").trim(), "execstack: X");
    let img = read(&file);
    assert_eq!(
        std::fs::metadata(&file).unwrap().len(),
        size,
        "grew the file for a table-only change"
    );
    assert_eq!(loads(&img).len(), loads_before, "added a PT_LOAD");
    assert!(
        loads(&img).iter().all(|p| p.filesz > 0),
        "an empty PT_LOAD was appended"
    );
    assert_table_behind_elf_header(&file);
    drop(img);
    assert_runs(&file);
}
