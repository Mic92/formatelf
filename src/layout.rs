//! Assign on-disk offsets after ops change section sizes, then hand off to the
//! serializer.
//!
//! Two placements, picked in [`finalize`]:
//!
//! * **Header layout** — `ET_EXEC` files, and any file with a trailing overlay
//!   or a `.bun` section. The whole file moves up by whole pages and a new
//!   loadable segment, the *header LOAD*, is mapped just below the image at
//!   file offset 0. It holds the ELF header, the (grown) program header table
//!   and every section that had to move. The original first `PT_LOAD` is cut
//!   back to its first surviving byte, so on later runs the header LOAD can grow
//!   into that space instead of costing a page each time. Nothing is ever mapped
//!   above the image (bun templates and overlays need that) and every fixed
//!   address is kept (executables need that).
//! * **Append layout** — other `ET_DYN` files. The program header table grows
//!   where the linker put it when the room behind it can be made, and otherwise
//!   moves right behind the ELF header, where binutils expects it; the moved
//!   sections go into a fresh `PT_LOAD` past the end of the file at a virtual
//!   address chosen independently, right above the last existing segment. The
//!   output's size therefore tracks how much data was added, never how far
//!   apart the input's segments are. A trailing overlay is rewritten last so
//!   tools that seek back from EOF keep finding it.
//!
//! Both layouts write the section header table last, ending exactly at EOF
//! (an overlay excepted: it stays last and the table goes right before it, or
//! into the header LOAD).
//!
//! Which sections move: those that grew or are new; everything an earlier run
//! of this engine parked in an appended region (re-patching then reuses that
//! space instead of stacking another region); and the leading sections of the
//! first `PT_LOAD` up to the last one of them that moves anyway. That prefix is
//! what lets the program header table grow in place (append layout) and the
//! header LOAD extend into the vacated bytes (header layout). The reference
//! patchelf moves the same set.

use crate::codec;
use crate::error::{Error, Result};
use crate::ir::{self, ElfImage, Phdr, Shdr, pf, shf, sht};
use crate::parser;
use crate::serialize;
use crate::verify;

/// A section relocated by relayout: its old address range and new address, used
/// to rebase the dynamic tags that pointed into it.
struct MovedSection {
    old_addr: u64,
    old_size: u64,
    new_addr: u64,
}

/// A byte range in the file, or equivalently an address range.
#[derive(Clone, Copy, Debug)]
struct Span {
    start: u64,
    end: u64,
}

impl Span {
    fn new(start: u64, end: u64) -> Self {
        Self { start, end }
    }

    /// Whether `addr` lies in `[start, end)`.
    fn holds(self, addr: u64) -> bool {
        addr >= self.start && addr < self.end
    }

    fn contains(self, other: Span) -> bool {
        other.start >= self.start && other.end <= self.end
    }

    fn overlaps(self, other: Span) -> bool {
        self.start < other.end && other.start < self.end
    }
}

/// File range of a section's contents; `None` for `SHT_NOBITS` or empty ones.
fn file_span(s: &Shdr) -> Option<Span> {
    (s.sh_type != sht::NOBITS && s.size != 0)
        .then(|| Span::new(s.offset, s.offset.saturating_add(s.size)))
}

/// File range of a segment's data; `None` when it carries none.
fn seg_span(p: &Phdr) -> Option<Span> {
    (p.filesz != 0).then(|| Span::new(p.offset, p.offset.saturating_add(p.filesz)))
}

/// Address range of a `PT_LOAD`, file-backed part and BSS alike.
fn load_span(p: &Phdr) -> Span {
    Span::new(p.vaddr, p.vaddr.saturating_add(p.memsz))
}

/// Where the overlay of `original` starts: non-zero bytes past everything its
/// headers, sections and segments describe, found by seeking back from EOF
/// (self-extracting archives, `bun build --compile` output). Zero padding,
/// such as the byte the append layout adds for readelf, does not count.
fn overlay_start(original: &[u8]) -> Result<Option<u64>> {
    let image = parser::parse(original)?;
    let pht_end = pht_span(&image).end;
    let sht_end = image
        .ehdr
        .shoff
        .saturating_add(image.shdrs.len() as u64 * u64::from(image.ehdr.shentsize));
    let sections = image
        .shdrs
        .iter()
        .filter(|s| s.sh_type != sht::NOBITS)
        .map(|s| s.offset.saturating_add(s.size));
    let segments = image
        .phdrs
        .iter()
        .map(|p| p.offset.saturating_add(p.filesz));
    let end = sections
        .chain(segments)
        .fold(pht_end.max(sht_end), u64::max);
    let tail = usize::try_from(end).ok().and_then(|e| original.get(e..));
    Ok(tail
        .is_some_and(|t| t.iter().any(|&b| b != 0))
        .then_some(end))
}

fn round_up(v: u64, align: u64) -> u64 {
    if align <= 1 {
        v
    } else {
        v.div_ceil(align).saturating_mul(align)
    }
}

fn dyn_idx(image: &ElfImage<'_>) -> Option<usize> {
    image.shdrs.iter().position(|s| s.sh_type == sht::DYNAMIC)
}

/// Final on-disk size of a section. The `.dynamic` section is driven by the
/// `dynamic` array (re-encoded later by `sync_dynamic`); shrinking it keeps the
/// original size with a zeroed tail, so only genuine growth counts here.
fn section_len(image: &ElfImage<'_>, i: usize) -> u64 {
    if Some(i) == dyn_idx(image) {
        let encoded = image.dynamic.len() as u64 * codec::dyn_size(image.enc.class) as u64;
        encoded.max(image.shdrs[i].size)
    } else {
        image.section_data[i].len() as u64
    }
}

/// Re-encode the dynamic array into its section data, zero-padding to the
/// header size so a shrunk array's trailing `DT_NULL` still terminates. Called
/// once, after address fixups, so it captures the final entry values.
fn sync_dynamic(image: &mut ElfImage<'_>) -> Result<()> {
    let Some(idx) = dyn_idx(image) else {
        return Ok(());
    };
    let mut bytes = Vec::new();
    for d in &image.dynamic {
        codec::write_dyn(image.enc, d, &mut bytes)?;
    }
    let want = crate::ir::try_usize(image.shdrs[idx].size)?;
    bytes.resize(want.max(bytes.len()), 0);
    image.section_data[idx] = std::borrow::Cow::Owned(bytes);
    Ok(())
}

fn grown_sections(image: &ElfImage<'_>) -> Vec<usize> {
    (0..image.shdrs.len())
        .filter(|&i| {
            image.shdrs[i].sh_type != sht::NOBITS && section_len(image, i) != image.shdrs[i].size
        })
        .collect()
}

fn ehsize(image: &ElfImage<'_>) -> u64 {
    u64::from(image.ehdr.ehsize)
}

fn pht_len(image: &ElfImage<'_>) -> u64 {
    image.phdrs.len() as u64 * u64::from(image.ehdr.phentsize)
}

fn pht_span(image: &ElfImage<'_>) -> Span {
    Span::new(image.ehdr.phoff, image.ehdr.phoff + pht_len(image))
}

fn load_indices(image: &ElfImage<'_>) -> Vec<usize> {
    image
        .phdrs
        .iter()
        .enumerate()
        .filter(|(_, p)| p.p_type == ir::pt::LOAD)
        .map(|(i, _)| i)
        .collect()
}

/// The `PT_LOAD` whose file range holds `off`.
fn load_at(image: &ElfImage<'_>, off: u64) -> Option<usize> {
    image
        .phdrs
        .iter()
        .position(|p| p.p_type == ir::pt::LOAD && off >= p.offset && off < p.offset + p.filesz)
}

/// The lowest `PT_LOAD` in memory (ties broken by file offset).
fn first_load(image: &ElfImage<'_>) -> Option<usize> {
    image
        .phdrs
        .iter()
        .enumerate()
        .filter(|(_, p)| p.p_type == ir::pt::LOAD)
        .min_by_key(|(_, p)| (p.vaddr, p.offset))
        .map(|(i, _)| i)
}

fn page_size_for(image: &ElfImage<'_>, forced: Option<u64>) -> u64 {
    forced.unwrap_or_else(|| ir::page_size(image.ehdr.machine))
}

/// Whether the program header table, at its current size, sits inside a
/// `PT_LOAD` and clear of every other byte described by the file.
fn pht_fits_in_place(image: &ElfImage<'_>) -> bool {
    let t = pht_span(image);
    let covered = image
        .phdrs
        .iter()
        .any(|p| p.p_type == ir::pt::LOAD && t.start >= p.offset && t.end <= p.offset + p.filesz);
    covered
        && image.shdrs.iter().filter_map(file_span).all(|s| {
            // A section enclosing the table (e.g. a `.pht` the linker placed
            // it in) is its container, not an occupant.
            s.contains(t) || !s.overlaps(t)
        })
        // The LOADs are the table's container and PT_PHDR its own record.
        && image
            .phdrs
            .iter()
            .filter(|p| !matches!(p.p_type, ir::pt::PHDR | ir::pt::LOAD))
            .filter_map(seg_span)
            .all(|s| !s.overlaps(t))
}

/// Widest `PT_LOAD` alignment the append layout honours. Linkers record their
/// max-page-size here (`x86_64`'s is 2 MiB); anything larger or not a power of
/// two is a corrupted header, not a promise to keep.
const MAX_ALIGN: u64 = 1 << 21;

/// Smallest page size `--page-size` may declare.
const MIN_PAGE: u64 = 0x1000;

/// Whether `n` is a page size the engine will work with: a power of two
/// between 4 KiB and 2 MiB. `--page-size` declares the page size of the
/// target machine (the kernel maps at that granularity; linkers round
/// segments to it), not a request for coarser alignment.
#[must_use]
pub fn page_size_valid(n: u64) -> bool {
    n.is_power_of_two() && (MIN_PAGE..=MAX_ALIGN).contains(&n)
}

/// Whether an output of `total` bytes is in proportion to its input: a
/// relayout copies each moved section once and pads to the alignment, so
/// anything beyond that (a hostile `p_align`, a BSS of 2^64) is a bug or an
/// attack, and is refused before a byte is written.
fn within_budget(orig_len: u64, copied: u64, headers: u64, total: u64, page: u64) -> bool {
    let padding = MAX_ALIGN.saturating_add(page.saturating_mul(64));
    total
        <= orig_len
            .saturating_add(copied)
            .saturating_add(headers)
            .saturating_add(padding)
}

/// # Errors
/// Returns an error for an ELF type that cannot be relaid out, a `page_size`
/// that is not a page size, a relayout out of proportion with its input, or
/// propagates a verification failure.
pub fn plan(
    image: &mut ElfImage<'_>,
    original: &[u8],
    page_size: Option<u64>,
    debug: bool,
    no_clobber: bool,
) -> Result<serialize::Placement> {
    if let Some(p) = page_size
        && !page_size_valid(p)
    {
        return Err(Error::Cli(format!(
            "invalid page size {p:#x}: must be a power of two between {MIN_PAGE:#x} and {MAX_ALIGN:#x}"
        )));
    }
    let grown = grown_sections(image);
    // A pushed program header (e.g. a new PT_GNU_STACK) does not grow any
    // section but still needs room for the table.
    let orig_phnum = codec::read_ehdr(original)?.2 as usize;
    let phdrs_grew = image.phdrs.len() > orig_phnum;
    let orig_len = original.len() as u64;
    if grown.is_empty() && (!phdrs_grew || pht_fits_in_place(image)) {
        if debug {
            eprintln!("formatelf: no section grew; rewriting in place");
        }
        // Removing entries shifts later slots, so the slot-relative
        // DT_MIPS_RLD_MAP_REL offset can change without any section moving.
        fixup_mips_rld_map_rel(image);
        sync_dynamic(image)?;
        if phdrs_grew {
            let vaddr = load_at(image, image.ehdr.phoff)
                .map(|i| image.phdrs[i].vaddr + (image.ehdr.phoff - image.phdrs[i].offset));
            sync_phdr_segment(image, vaddr, 0);
        }
        verify::run(image, orig_len)?;
        return Ok(serialize::Placement {
            total: orig_len,
            ..serialize::Placement::default()
        });
    }
    if debug {
        eprintln!("formatelf: {} section(s) grew; relaying out", grown.len());
    }
    if image.ehdr.e_type != ir::et::DYN && image.ehdr.e_type != ir::et::EXEC {
        return Err(Error::Unsupported(
            "unsupported ELF type for relayout".into(),
        ));
    }
    // Checked on the file as read: ops may already have added headers.
    let overlay = overlay_start(original)?;
    let keep_tail = overlay.is_some();
    let bun = image.find_section(".bun").is_some();
    if keep_tail || bun || image.ehdr.e_type == ir::et::EXEC {
        // Work on a copy so an inapplicable header attempt (no room below the
        // image base) leaves the append fallback with a pristine image.
        let mut shifted = image.clone();
        if let Some(placement) = relayout_shifted(
            &mut shifted,
            original,
            &grown,
            page_size,
            keep_tail,
            !no_clobber,
            debug,
        )? {
            *image = shifted;
            return Ok(placement);
        }
        if keep_tail {
            eprintln!(
                "formatelf: warning: no room below the image; inserting the new data before the overlay"
            );
        }
    }
    relayout_appended(
        image,
        original,
        &grown,
        page_size,
        !no_clobber,
        overlay,
        debug,
    )
}
/// Stream the image that [`plan`] laid out.
///
/// # Errors
/// Propagates a serialization failure.
pub fn write(
    image: &ElfImage<'_>,
    original: &[u8],
    placement: &serialize::Placement,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    serialize::write_placed(image, original, placement, out)
}

/// [`plan`] followed by [`write`].
///
/// # Errors
/// As [`plan`] and [`write`].
pub fn finalize(
    image: &mut ElfImage<'_>,
    original: &[u8],
    page_size: Option<u64>,
    debug: bool,
    no_clobber: bool,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    let placement = plan(image, original, page_size, debug, no_clobber)?;
    write(image, original, &placement, out)
}

/// An appended region an earlier run created, to be reused rather than added to.
struct PriorRegion {
    loads: Vec<usize>,
    start: u64,
}

/// The region an earlier relayout appended, when `reclaim` is set and the file
/// carries one. Recognized by its `PT_LOAD`: either the previous engine's
/// region, which started exactly at the relocated program header table, or a
/// trailing run of LOADs that nothing else maps into and that holds only data
/// this run is free to move again.
fn prior_region(image: &ElfImage<'_>, reclaim: bool) -> Option<PriorRegion> {
    if !reclaim {
        return None;
    }
    let loads = load_indices(image);
    let table = pht_span(image);
    if table.start != ehsize(image)
        && let Some(i) = loads
            .iter()
            .copied()
            .find(|&i| image.phdrs[i].offset == table.start)
    {
        return Some(PriorRegion {
            loads: vec![i],
            start: image.phdrs[i].offset,
        });
    }

    let mut rest = loads;
    let mut group = Vec::new();
    while let Some(i) = rest.pop() {
        let p = &image.phdrs[i];
        let file_end = rest
            .iter()
            .map(|&j| image.phdrs[j].offset.saturating_add(image.phdrs[j].filesz))
            .max()
            .unwrap_or(0);
        let mem_top = rest
            .iter()
            .map(|&j| image.phdrs[j].vaddr.saturating_add(image.phdrs[j].memsz))
            .max()
            .unwrap_or(0);
        // Our regions carry no BSS and sit past everything else, in the file
        // and in memory.
        if p.offset < file_end || p.vaddr < mem_top || p.filesz != p.memsz {
            break;
        }
        let range = load_span(p);
        let inside: Vec<usize> = (0..image.shdrs.len())
            .filter(|&k| {
                let s = &image.shdrs[k];
                s.flags & shf::ALLOC != 0 && s.sh_type != sht::NOBITS && range.holds(s.addr)
            })
            .collect();
        // Every alloc section must be described consistently by address and
        // offset (in this LOAD or outside it on both counts), and a region
        // holding BSS is not one of ours.
        let file_range = Span::new(p.offset, p.offset.saturating_add(p.filesz));
        let stray = (0..image.shdrs.len()).any(|k| {
            let s = &image.shdrs[k];
            s.flags & shf::ALLOC != 0
                && if s.sh_type == sht::NOBITS {
                    range.holds(s.addr)
                } else {
                    range.holds(s.addr) != file_range.holds(s.offset)
                }
        });
        let ranges: Vec<Span> = inside
            .iter()
            .filter(|&&k| image.shdrs[k].addr != 0)
            .map(|&k| {
                Span::new(
                    image.shdrs[k].addr,
                    image.shdrs[k].addr + image.shdrs[k].size,
                )
            })
            .collect();
        // A segment in the range must be the face of a section in it (it
        // follows that section out), never data the section list misses.
        let orphan = image.phdrs.iter().enumerate().any(|(pi, q)| {
            pi != i
                && q.p_type != ir::pt::LOAD
                && q.filesz != 0
                && range.holds(q.vaddr)
                && !inside
                    .iter()
                    .any(|&k| Span::new(q.vaddr, q.vaddr + q.filesz).holds(image.shdrs[k].addr))
        });
        if inside.is_empty() || stray || orphan || has_address_refs(image, &ranges) {
            break;
        }
        group.push(i);
    }
    let start = group.iter().map(|&i| image.phdrs[i].offset).min()?;
    Some(PriorRegion {
        loads: group,
        start,
    })
}

fn remove_loads(image: &mut ElfImage<'_>, prior: Option<&PriorRegion>) {
    if let Some(p) = prior {
        // Highest index first, so the others keep theirs.
        let mut idx = p.loads.clone();
        idx.sort_unstable();
        for &i in idx.iter().rev() {
            image.phdrs.remove(i);
        }
    }
}

/// Sections that must be laid out fresh regardless of placement: the grown
/// ones plus whatever lives at or past `start` (a reclaimed region).
fn base_set(image: &ElfImage<'_>, grown: &[usize], start: Option<u64>) -> Vec<usize> {
    (0..image.shdrs.len())
        .filter(|&i| {
            let s = &image.shdrs[i];
            s.sh_type != sht::NOBITS
                && !image.section_data[i].is_empty()
                && (grown.contains(&i) || start.is_some_and(|r| s.offset >= r))
        })
        .collect()
}

/// Drop the `PT_LOAD`s of a reclaimed region once nothing that stays lives in
/// them (the one holding the program header table always stays).
fn drop_emptied_loads(image: &mut ElfImage<'_>, base: &[usize]) {
    let keep = load_at(image, image.ehdr.phoff).or_else(|| first_load(image));
    let mut i = 0;
    while i < image.phdrs.len() {
        let range = load_span(&image.phdrs[i]);
        let is_load = image.phdrs[i].p_type == ir::pt::LOAD;
        let holds_moved = base.iter().any(|&k| range.holds(image.shdrs[k].addr));
        let holds_kept = (0..image.shdrs.len()).any(|k| {
            let s = &image.shdrs[k];
            !base.contains(&k) && s.flags & shf::ALLOC != 0 && range.holds(s.addr)
        }) || image.phdrs.iter().enumerate().any(|(pi, q)| {
            pi != i
                && q.p_type != ir::pt::LOAD
                && q.filesz != 0
                && range.holds(q.vaddr)
                && matches!(segment_follow(image, pi, base), Follow::Kept)
        });
        if is_load && Some(i) != keep && holds_moved && !holds_kept {
            image.phdrs.remove(i);
        } else {
            i += 1;
        }
    }
}

/// Decide which sections are laid out fresh. Besides `base`, the alloc sections
/// of `anchor` that sit below `cut` move too: the layout re-trims that LOAD up
/// to `cut` (header layout) or grows the program header table into that range
/// (append layout), so nothing may stay there. A section that encloses the
/// whole grown table (`table`) is the table's own container and stays.
/// Executable sections never move this way, nor do sections that relocations
/// or symbols point into: both are reached through absolute addresses.
fn relocation_set(
    image: &ElfImage<'_>,
    base: &[usize],
    region_start: Option<u64>,
    anchor: Option<usize>,
    cut: Option<u64>,
    table: Option<Span>,
) -> Vec<usize> {
    (0..image.shdrs.len())
        .filter(|&i| {
            let s = &image.shdrs[i];
            if s.sh_type == sht::NOBITS || image.section_data[i].is_empty() {
                return false;
            }
            if base.contains(&i) || region_start.is_some_and(|r| s.offset >= r) {
                return true;
            }
            match (anchor, cut) {
                (Some(a), Some(cut)) => {
                    let f = &image.phdrs[a];
                    let span = Span::new(s.addr, s.addr + s.size);
                    s.flags & shf::ALLOC != 0
                        && s.flags & shf::EXECINSTR == 0
                        && s.addr >= f.vaddr
                        && s.addr < cut
                        && !table.is_some_and(|t| span.contains(t))
                        && !has_address_refs(image, &[span])
                }
                _ => false,
            }
        })
        .collect()
}

/// Note sections (`SHT_NOTE`, `SHF_ALLOC`) whose address lies in `range`, in
/// address order.
fn notes_in(image: &ElfImage<'_>, range: Span) -> Vec<usize> {
    let mut v: Vec<usize> = (0..image.shdrs.len())
        .filter(|&i| {
            let s = &image.shdrs[i];
            s.sh_type == ir::sht::NOTE
                && s.flags & shf::ALLOC != 0
                && range.holds(s.addr)
                && s.size != 0
        })
        .collect();
    v.sort_by_key(|&i| image.shdrs[i].addr);
    v
}

/// What a non-load segment describes once the `relocate`d sections have moved.
#[derive(Clone, Copy, Debug)]
enum Follow {
    /// It frames bytes that stay (or carries none).
    Kept,
    /// It framed exactly part of one relocated section: follow that section.
    Section(usize),
    /// A note segment whose note sections all moved: span them where they are now.
    Notes { first: usize, last: usize },
    /// A note segment over both moved and retained notes: it keeps the moved
    /// ones and a new segment is added for the rest.
    Split {
        first: usize,
        last: usize,
        first_kept: usize,
        last_kept: usize,
    },
}

fn segment_follow(image: &ElfImage<'_>, pi: usize, relocate: &[usize]) -> Follow {
    let p = &image.phdrs[pi];
    let Some(span) = seg_span(p) else {
        return Follow::Kept;
    };
    if p.p_type == ir::pt::NOTE {
        let inner = notes_in(image, Span::new(p.vaddr, p.vaddr + p.filesz));
        if !inner.is_empty() {
            let (moved, kept): (Vec<usize>, Vec<usize>) =
                inner.iter().partition(|&&i| relocate.contains(&i));
            return match (moved.first(), kept.first()) {
                (Some(&first), None) => Follow::Notes {
                    first,
                    last: *moved.last().unwrap(),
                },
                (Some(&first), Some(&first_kept)) => Follow::Split {
                    first,
                    last: *moved.last().unwrap(),
                    first_kept,
                    last_kept: *kept.last().unwrap(),
                },
                (None, _) => Follow::Kept,
            };
        }
    }
    let followed = relocate
        .iter()
        .copied()
        .find(|&i| file_span(&image.shdrs[i]).is_some_and(|s| s.contains(span)));
    match followed {
        Some(i) => Follow::Section(i),
        None => Follow::Kept,
    }
}

fn follow_table(image: &ElfImage<'_>, relocate: &[usize]) -> Vec<Follow> {
    (0..image.phdrs.len())
        .map(|pi| segment_follow(image, pi, relocate))
        .collect()
}

fn count_note_splits(image: &ElfImage<'_>, relocate: &[usize]) -> usize {
    follow_table(image, relocate)
        .iter()
        .filter(|f| matches!(f, Follow::Split { .. }))
        .count()
}

/// Lowest address of a byte of `f` that survives the relayout: a retained alloc
/// section, a segment that stays put, or the entry point. `None` when nothing
/// of `f` remains.
fn first_kept_addr(
    image: &ElfImage<'_>,
    f: usize,
    relocate: &[usize],
    follows: &[Follow],
) -> Option<u64> {
    let range = load_span(&image.phdrs[f]);
    let mut min = None::<u64>;
    let mut see = |a: u64| min = Some(min.map_or(a, |m: u64| m.min(a)));
    for (i, s) in image.shdrs.iter().enumerate() {
        if !relocate.contains(&i) && s.flags & shf::ALLOC != 0 && range.holds(s.addr) {
            see(s.addr);
        }
    }
    for (pi, p) in image.phdrs.iter().enumerate() {
        // The program header table moves to the header LOAD; everything else
        // that stays counts, even segments without a section behind them.
        if pi != f
            && !matches!(p.p_type, ir::pt::LOAD | ir::pt::PHDR)
            && p.filesz != 0
            && range.holds(p.vaddr)
            && matches!(follows[pi], Follow::Kept)
        {
            see(p.vaddr);
        }
    }
    if range.holds(image.ehdr.entry) {
        see(image.ehdr.entry);
    }
    min
}

/// End of the last byte the file must keep: the program header table plus every
/// retained section and the segments that stay put. Tables, regions and
/// segments a relayout replaces are not counted, so they drop off the end of
/// the output.
fn kept_end(image: &ElfImage<'_>, relocate: &[usize], follows: &[Follow]) -> u64 {
    let mut end = pht_span(image).end.max(ehsize(image));
    for (i, s) in image.shdrs.iter().enumerate() {
        if !relocate.contains(&i) && s.sh_type != sht::NOBITS {
            end = end.max(s.offset.saturating_add(s.size));
        }
    }
    for (pi, p) in image.phdrs.iter().enumerate() {
        // LOADs stay (minus what the trim takes off them, which is at their
        // start); other segments only when they do not follow a moved section.
        // PT_PHDR is re-pointed at the table's new spot above.
        if p.p_type == ir::pt::LOAD
            || (p.p_type != ir::pt::PHDR && matches!(follows[pi], Follow::Kept))
        {
            end = end.max(p.offset.saturating_add(p.filesz));
        }
    }
    end
}

/// File offset of the first byte that stays: the lowest offset among retained
/// sections and the segments that stay put. `u64::MAX` when nothing is kept.
fn kept_file_start(image: &ElfImage<'_>, relocate: &[usize], follows: &[Follow]) -> u64 {
    let mut start = u64::MAX;
    for (i, s) in image.shdrs.iter().enumerate() {
        if !relocate.contains(&i) && s.sh_type != sht::NOBITS && s.size != 0 {
            start = start.min(s.offset);
        }
    }
    // LOADs are covered by their sections (and the first one is being replaced);
    // the other segments carry data of their own.
    for (pi, p) in image.phdrs.iter().enumerate() {
        if p.filesz != 0
            && matches!(follows[pi], Follow::Kept)
            && !matches!(p.p_type, ir::pt::PHDR | ir::pt::LOAD)
        {
            start = start.min(p.offset);
        }
    }
    start
}

/// The appended/prepended region: `head` bytes (ELF header, program header
/// table and, for overlays, the section header table) and the relocated
/// sections, executable ones (the entry stub) last on their own page so no
/// mapping is W+X. Offsets are region-relative.
struct Region {
    sections: Vec<usize>,
    offsets: Vec<u64>,
    /// End of the data part == start of the exec page (== `len` without one)
    data_len: u64,
    len: u64,
    /// 1, or 2 with an exec part
    loads: usize,
    data_flags: u32,
}

impl Region {
    /// `head(n)` is the caller's header size given `n` new `PT_LOAD`s.
    fn plan(
        image: &ElfImage<'_>,
        relocate: Vec<usize>,
        head: impl Fn(usize) -> u64,
        page: u64,
    ) -> Region {
        let (mut sections, exec): (Vec<usize>, Vec<usize>) = relocate
            .into_iter()
            .partition(|&i| image.shdrs[i].flags & shf::EXECINSTR == 0);
        let loads = if exec.is_empty() { 1 } else { 2 };
        let (mut offsets, mut len) = region_layout(image, &sections, head(loads));
        let mut data_len = len;
        let data_flags = pf::R
            | if sections
                .iter()
                .any(|&i| image.shdrs[i].flags & shf::WRITE != 0)
            {
                pf::W
            } else {
                0
            };
        if !exec.is_empty() {
            data_len = round_up(len, page);
            let (exec_offsets, exec_end) = region_layout(image, &exec, data_len);
            sections.extend(exec);
            offsets.extend(exec_offsets);
            len = exec_end;
        }
        Region {
            sections,
            offsets,
            data_len,
            len,
            loads,
            data_flags,
        }
    }

    /// Place the sections at file offset `off` == address `vaddr` and return the
    /// covering `PT_LOAD`s (data sized `data_len`, then exec R+X), both with
    /// `p_align`.
    fn emit(
        &self,
        image: &mut ElfImage<'_>,
        off: u64,
        vaddr: u64,
        align: u64,
    ) -> Result<(Vec<MovedSection>, Vec<Phdr>)> {
        let moves = place_relocated(image, &self.sections, &self.offsets, off, vaddr)?;
        let mut phdrs = vec![load(self.data_flags, off, vaddr, self.data_len, align)];
        if self.loads == 2 {
            // `data_len` is page-rounded so the exec page starts on its own.
            let x = self.data_len;
            phdrs.push(load(
                pf::R | pf::X,
                off.saturating_add(x),
                vaddr.saturating_add(x),
                self.len - x,
                align,
            ));
            if let Some(idx) = image.find_section(crate::stub::SECTION) {
                image.ehdr.entry = image.shdrs[idx].addr + crate::stub::CODE_OFFSET;
            }
        }
        Ok((moves, phdrs))
    }
}

fn load(flags: u32, offset: u64, vaddr: u64, size: u64, align: u64) -> Phdr {
    Phdr {
        p_type: ir::pt::LOAD,
        flags,
        offset,
        vaddr,
        paddr: vaddr,
        filesz: size,
        memsz: size,
        align,
    }
}

/// How far the header layout moves the file, and where the header LOAD lands:
/// whole pages below the first LOAD's page. `None` when there is no room there
/// (or only below `mmap_min_addr`, which the kernel refuses to map).
fn plan_shift(
    image: &ElfImage<'_>,
    f: usize,
    region: &Region,
    first_kept: Option<u64>,
    kept_start: u64,
    page: u64,
) -> Option<(u64, u64)> {
    let first = &image.phdrs[f];
    let base_vaddr = first.vaddr - first.vaddr % page;
    // Pages of shift. The header LOAD may run up to the page holding the first
    // surviving byte of the image (or of the next LOAD when nothing survives);
    // it never shares a page with a differently-protected mapping.
    let next_load = image
        .phdrs
        .iter()
        .enumerate()
        .filter(|(i, p)| *i != f && p.p_type == ir::pt::LOAD)
        .map(|(_, p)| p.vaddr)
        .min();
    let ceiling = first_kept.or(next_load).map(|a| a - a % page);
    let into_image = ceiling.map_or(0, |c| c.saturating_sub(base_vaddr));
    let for_data = region.data_len.saturating_sub(into_image).div_ceil(page);
    // In the file, the header LOAD must stop before the first byte that stays
    // (a stripped file has its segments packed right behind the header).
    let for_file = region
        .data_len
        .saturating_sub(kept_start.min(u64::MAX - 1))
        .div_ceil(page);
    let for_exec = if region.loads == 2 {
        region.len.div_ceil(page)
    } else {
        0
    };
    // A code-bearing first LOAD is never merged with the header LOAD (that
    // would make it W+X), and the ELF header must be at the start of a file
    // the header LOAD maps from offset 0.
    let minimum = u64::from(first.flags & pf::X != 0 || first.offset != 0);
    let shift = for_data
        .max(for_exec)
        .max(for_file)
        .max(minimum)
        .saturating_mul(page);
    // Room below the image, and above mmap_min_addr.
    (base_vaddr >= shift && base_vaddr - shift >= 0x1_0000).then(|| (shift, base_vaddr - shift))
}

/// Header layout (see module doc). Returns `Ok(None)` without touching the
/// image when there is no room below the image, so the caller can fall back to
/// the append layout.
#[allow(clippy::too_many_arguments)]
fn relayout_shifted(
    image: &mut ElfImage<'_>,
    original: &[u8],
    grown: &[usize],
    page_size: Option<u64>,
    keep_tail: bool,
    reclaim: bool,
    debug: bool,
) -> Result<Option<serialize::Placement>> {
    let sec_align = codec::dyn_size(image.enc.class) as u64;
    let phdr_size = codec::phdr_size(image.enc.class) as u64;
    let shdr_size = codec::shdr_size(image.enc.class) as u64;
    let page = page_size_for(image, page_size);
    let orig_len = original.len() as u64;

    let prior = prior_region(image, reclaim);
    let region_start = prior.as_ref().map(|p| p.start);
    remove_loads(image, prior.as_ref());
    let base = base_set(image, grown, region_start);
    drop_emptied_loads(image, &base);
    let Some(f) = first_load(image) else {
        return Ok(None);
    };
    let first = image.phdrs[f].clone();

    // Everything of the first LOAD before its last moved section moves too:
    // the LOAD is re-trimmed up to there.
    let cut = base
        .iter()
        .filter(|&&i| load_span(&first).holds(image.shdrs[i].addr))
        .map(|&i| image.shdrs[i].addr.saturating_add(image.shdrs[i].size))
        .max();
    let relocate = relocation_set(image, &base, region_start, Some(f), cut, None);
    let splits = count_note_splits(image, &relocate);
    let mut follows = follow_table(image, &relocate);
    let first_kept = first_kept_addr(image, f, &relocate, &follows);
    // In the file's current coordinates; the shift is added below.
    let kept = kept_end(image, &relocate, &follows);
    let kept_start = kept_file_start(image, &relocate, &follows);

    // Region head: ELF header + program header table (+ section header table
    // when the overlay must stay last). The first LOAD leaves the table when
    // nothing of it survives.
    let shnum = image.shdrs.len() as u64;
    let head = |loads: usize| {
        let kept_loads = image.phdrs.len() + loads + splits - usize::from(first_kept.is_none());
        ehsize(image)
            + kept_loads as u64 * phdr_size
            + if keep_tail {
                round_up(shnum * shdr_size, sec_align)
            } else {
                0
            }
    };
    let region = Region::plan(image, relocate.clone(), head, page);

    let Some((shift, header_vaddr)) = plan_shift(image, f, &region, first_kept, kept_start, page)
    else {
        return Ok(None);
    };
    if debug {
        eprintln!(
            "formatelf: shifting the file by {shift:#x}; header LOAD at {header_vaddr:#x} \
             (data {:#x}..{:#x}, first kept {first_kept:#x?}, kept file start {kept_start:#x})",
            ehsize(image),
            region.data_len
        );
    }

    apply_shift(image, shift, page, f, first_kept, &mut follows);

    let (moves, new_loads) = region.emit(image, 0, header_vaddr, page)?;
    sync_segments(
        image,
        &relocate,
        &follows,
        Some(header_vaddr.saturating_add(ehsize(image))),
        new_loads.len(),
    );
    // The header LOAD has the lowest address and the kernel walks LOADs in
    // order to lay out BSS, so the new segments go ahead of every other LOAD.
    let at = image
        .phdrs
        .iter()
        .position(|p| p.p_type == ir::pt::LOAD)
        .unwrap_or(image.phdrs.len());
    image.phdrs.splice(at..at, new_loads);

    // The section header table ends the file, unless an overlay must stay last:
    // then it goes into the header LOAD, behind the program header table.
    let total = if keep_tail {
        image.ehdr.shoff = ehsize(image) + pht_len(image);
        shift.saturating_add(orig_len)
    } else {
        image.ehdr.shoff = shift.saturating_add(round_up(kept, sec_align));
        image.ehdr.shoff.saturating_add(shnum * shdr_size)
    };

    fixup_dynamic_addrs(image, &moves);
    sync_dynamic(image)?;
    check_total(image, orig_len, &relocate, total, page)?;

    verify::run_with_page(image, total, page)?;
    Ok(Some(serialize::Placement {
        total,
        shift,
        tail: None,
    }))
}

/// Move every original byte `shift` later (in the file), write the program
/// header table fresh behind the ELF header, and cut the first LOAD `f` back
/// to its first surviving byte (or drop it when nothing survives).
fn apply_shift(
    image: &mut ElfImage<'_>,
    shift: u64,
    page: u64,
    f: usize,
    first_kept: Option<u64>,
    follows: &mut Vec<Follow>,
) {
    // The shift is a whole number of pages but not necessarily of every
    // `p_align`, so each LOAD now promises only what it keeps: its alignment
    // capped at the page size (as the reference's output does), which is also
    // what binutils expects.
    for p in &mut image.phdrs {
        p.offset = p.offset.saturating_add(shift);
        if p.p_type == ir::pt::LOAD {
            p.align = p.align.max(1).min(page);
        }
    }
    for s in &mut image.shdrs {
        s.offset = s.offset.saturating_add(shift);
    }
    image.ehdr.phoff = ehsize(image);

    if let Some(k) = first_kept {
        let p = &mut image.phdrs[f];
        let cut = k - p.vaddr;
        p.offset = p.offset.saturating_add(cut);
        p.vaddr = k;
        p.paddr = k;
        p.filesz = p.filesz.saturating_sub(cut);
        p.memsz = p.memsz.saturating_sub(cut);
    } else {
        image.phdrs.remove(f);
        // Keep the per-segment dispositions aligned with the table.
        follows.remove(f);
    }
}

/// The append layout's decision on where the table grows and what moves for it.
struct Plan {
    phoff: u64,
    pht_end: u64,
    relocate: Vec<usize>,
    follows: Vec<Follow>,
}

/// Lay out the table at `phoff` inside `anchor`, and the sections that move
/// for it. `None` when no LOAD maps `phoff`.
fn grow_table(
    image: &ElfImage<'_>,
    base: &[usize],
    region_start: Option<u64>,
    anchor: Option<usize>,
    phoff: u64,
    new_loads: usize,
    debug: bool,
) -> Option<Plan> {
    let a = anchor?;
    let phdr_size = codec::phdr_size(image.enc.class) as u64;
    let f = &image.phdrs[a];
    let start = f.vaddr.saturating_add(phoff.saturating_sub(f.offset));
    // Fixed point: the table's new end decides which note segments split, and a
    // split needs a table entry. Only the count is ratcheted up: a bigger table
    // can only move more sections, and reserving an entry a split no longer
    // needs is harmless.
    let mut splits = 0usize;
    let (mut relocate, mut pht_end);
    loop {
        let phnum = image.phdrs.len() + new_loads + splits;
        pht_end = phoff + phnum as u64 * phdr_size;
        let table = Span::new(start, start + phnum as u64 * phdr_size);
        relocate = relocation_set(
            image,
            base,
            region_start,
            anchor,
            Some(table.end),
            Some(table),
        );
        if debug {
            eprintln!("formatelf: table at {phoff:#x}..{pht_end:#x} moves {relocate:?}");
        }
        let n = count_note_splits(image, &relocate);
        if n <= splits {
            break;
        }
        splits = n;
    }
    let follows = follow_table(image, &relocate);
    Some(Plan {
        phoff,
        pht_end,
        relocate,
        follows,
    })
}

/// Whether everything in the way of the plan's grown table moves with it (or
/// encloses it), and everything the plan moves may move. Sections or segments
/// that would stay put make the spot unusable.
fn table_clear(image: &ElfImage<'_>, plan: &Plan) -> bool {
    let ranges: Vec<Span> = plan
        .relocate
        .iter()
        .filter(|&&i| image.shdrs[i].addr != 0)
        .map(|&i| {
            Span::new(
                image.shdrs[i].addr,
                image.shdrs[i].addr.saturating_add(image.shdrs[i].size),
            )
        })
        .collect();
    if has_address_refs(image, &ranges) {
        return false;
    }
    let table = Span::new(plan.phoff, plan.pht_end);
    let sections_clear = image
        .shdrs
        .iter()
        .enumerate()
        .all(|(i, s)| match file_span(s) {
            Some(span) => {
                !span.overlaps(table) || span.contains(table) || plan.relocate.contains(&i)
            }
            None => true,
        });
    let segments_clear = image
        .phdrs
        .iter()
        .enumerate()
        .all(|(pi, p)| match seg_span(p) {
            // The LOADs and PT_PHDR are the table's own mapping and record.
            Some(span) => {
                matches!(p.p_type, ir::pt::PHDR | ir::pt::LOAD)
                    || !span.overlaps(table)
                    || !matches!(plan.follows[pi], Follow::Kept)
            }
            None => true,
        });
    sections_clear && segments_clear
}

/// Pick where the program header table grows and what moves for it. The table
/// stays in the LOAD that maps it: the kernel passes `AT_PHDR` = load bias +
/// `e_phoff`, and the loader derives that bias from the first LOAD, so a table
/// moved elsewhere would be looked up at a stale address. Its spot: where it
/// is, or else right behind the ELF header, where binutils expects it. Either
/// way it grows into room made by moving whatever lies in its way; the first
/// spot where everything in the way may move wins.
///
/// # Errors
/// Returns an error when no `PT_LOAD` maps the table at all.
fn choose_table_spot(
    image: &ElfImage<'_>,
    base: &[usize],
    region_start: Option<u64>,
    new_loads: usize,
    debug: bool,
) -> Result<(Option<usize>, Plan)> {
    let mut spots: Vec<u64> = vec![image.ehdr.phoff];
    if image.ehdr.phoff != ehsize(image) {
        spots.push(ehsize(image));
    }
    if debug {
        eprintln!("formatelf: table spot {spots:?}");
    }
    let mut chosen = None;
    let mut fallback = None;
    for &phoff in &spots {
        let anchor = load_at(image, phoff);
        let Some(plan) = grow_table(image, base, region_start, anchor, phoff, new_loads, debug)
        else {
            continue;
        };
        if table_clear(image, &plan) {
            chosen = Some((anchor, plan));
            break;
        }
        fallback = fallback.or(Some((anchor, plan)));
    }
    chosen
        .or(fallback)
        .ok_or_else(|| Error::Unsupported("program header table is not inside any PT_LOAD".into()))
}

/// Names of `idxs`' sections, for the debug log.
fn section_names<'i>(image: &'i ElfImage<'_>, idxs: &[usize]) -> Vec<&'i str> {
    idxs.iter()
        .map(|&i| image.section_name(i).unwrap_or("?"))
        .collect()
}

/// Alignment the appended LOAD promises: the widest existing one, provided it
/// is a power of two up to [`MAX_ALIGN`], and at least the page — so every
/// LOAD keeps one alignment, as the reference's output does.
fn region_align(image: &ElfImage<'_>, page: u64) -> u64 {
    image
        .phdrs
        .iter()
        .filter(|p| p.p_type == ir::pt::LOAD)
        .fold(page, |a, p| {
            if p.align.is_power_of_two() && p.align <= MAX_ALIGN {
                a.max(p.align)
            } else {
                a
            }
        })
}

/// Refuse an output out of proportion with its input (see [`within_budget`]).
fn check_total(
    image: &ElfImage<'_>,
    orig_len: u64,
    relocate: &[usize],
    total: u64,
    page: u64,
) -> Result<()> {
    let copied: u64 = relocate
        .iter()
        .map(|&i| section_len(image, i))
        .fold(0, u64::saturating_add);
    let headers =
        ehsize(image) + pht_len(image) + image.shdrs.len() as u64 * u64::from(image.ehdr.shentsize);
    if within_budget(orig_len, copied, headers, total, page) {
        return Ok(());
    }
    Err(Error::Unsupported(format!(
        "relayout would grow the file from {orig_len} to {total} bytes; refusing"
    )))
}

/// Decide where the program header table grows and make its LOAD map it in
/// full. Returns the table's address, the relocation set and each segment's
/// disposition.
fn settle_table(
    image: &mut ElfImage<'_>,
    base: &[usize],
    region_start: Option<u64>,
    new_loads: usize,
    debug: bool,
) -> Result<(Option<u64>, Vec<usize>, Vec<Follow>)> {
    let (anchor, plan) = choose_table_spot(image, base, region_start, new_loads, debug)?;
    let Plan {
        phoff,
        pht_end,
        relocate,
        follows,
    } = plan;
    image.ehdr.phoff = phoff;
    let table_vaddr = anchor.map(|a| {
        let f = &image.phdrs[a];
        f.vaddr.saturating_add(phoff - f.offset)
    });
    if let Some(a) = anchor {
        let p = &mut image.phdrs[a];
        if pht_end > p.offset + p.filesz {
            p.filesz = pht_end - p.offset;
            p.memsz = p.memsz.max(p.filesz);
        }
    }
    Ok((table_vaddr, relocate, follows))
}

/// Append layout (see module doc). `overlay` is where a trailing overlay
/// starts, if any: it is rewritten at the end of the output, after the new
/// region and the section header table.
fn relayout_appended(
    image: &mut ElfImage<'_>,
    original: &[u8],
    grown: &[usize],
    page_size: Option<u64>,
    reclaim: bool,
    overlay: Option<u64>,
    debug: bool,
) -> Result<serialize::Placement> {
    let sec_align = codec::dyn_size(image.enc.class) as u64;
    let shdr_size = codec::shdr_size(image.enc.class) as u64;
    let page = page_size_for(image, page_size);
    let orig_len = original.len() as u64;

    let prior = prior_region(image, reclaim);
    let region_start = prior.as_ref().map(|p| p.start);
    remove_loads(image, prior.as_ref());
    let base = base_set(image, grown, region_start);
    drop_emptied_loads(image, &base);
    if debug {
        eprintln!("formatelf: grew {:?}", section_names(image, grown));
        if let Some(start) = region_start {
            let reclaimed: Vec<usize> = base
                .iter()
                .copied()
                .filter(|i| !grown.contains(i))
                .collect();
            eprintln!(
                "formatelf: reclaiming the region at {start:#x}: {:?}",
                section_names(image, &reclaimed)
            );
        }
    }
    let new_loads = if base.is_empty() {
        0
    } else if base
        .iter()
        .any(|&i| image.shdrs[i].flags & shf::EXECINSTR != 0)
    {
        2
    } else {
        1
    };

    let (table_vaddr, relocate, follows) =
        settle_table(image, &base, region_start, new_loads, debug)?;
    // Only the table changed (it grew into room that was already there, or
    // moved behind the ELF header): nothing to append, write in place.
    if relocate.is_empty() {
        sync_segments(image, &relocate, &follows, table_vaddr, 0);
        sync_dynamic(image)?;
        verify::run_with_page(image, orig_len, page)?;
        return Ok(serialize::Placement {
            total: orig_len,
            ..serialize::Placement::default()
        });
    }
    if debug {
        eprintln!(
            "formatelf: appending {} section(s) past the file end",
            relocate.len()
        );
        eprintln!("formatelf:   {:?}", section_names(image, &relocate));
    }

    let content_end = match (prior.is_some(), overlay) {
        (true, _) => kept_end(image, &relocate, &follows),
        (false, Some(o)) => o,
        (false, None) => orig_len,
    };
    let align = region_align(image, page);
    let start = round_up(content_end, align);
    if debug {
        eprintln!("formatelf: new region at {start:#x} (content ends at {content_end:#x})");
    }
    let region = Region::plan(image, relocate.clone(), |_| 0, page);
    let top = image
        .phdrs
        .iter()
        .filter(|p| p.p_type == ir::pt::LOAD)
        .map(|p| p.vaddr.saturating_add(p.memsz))
        .max()
        .unwrap_or(0);
    let vaddr = round_up(top, align);
    image.ehdr.shoff = round_up(start.saturating_add(region.len), sec_align);
    let sht_end = image
        .ehdr
        .shoff
        .saturating_add(image.shdrs.len() as u64 * shdr_size);
    let total = match overlay {
        Some(o) => sht_end + orig_len.saturating_sub(o),
        None => sht_end,
    };

    let (moves, new_phdrs) = region.emit(image, start, vaddr, align)?;
    sync_segments(image, &relocate, &follows, None, new_phdrs.len());
    image.phdrs.extend(new_phdrs);

    fixup_dynamic_addrs(image, &moves);
    sync_dynamic(image)?;
    check_total(image, orig_len, &relocate, total, page)?;

    verify::run_with_page(image, total, page)?;
    Ok(serialize::Placement {
        total,
        shift: 0,
        tail: overlay,
    })
}

/// Assign region-relative offsets to the `relocate`d sections starting at
/// `start`, honoring each section's `sh_addralign` (at least the dynamic-entry
/// size). Returns the offsets and the region end. The region base is
/// page-aligned, so an aligned offset yields an aligned address.
fn region_layout(image: &ElfImage<'_>, relocate: &[usize], start: u64) -> (Vec<u64>, u64) {
    let sec_align = codec::dyn_size(image.enc.class) as u64;
    let mut cur = start;
    let mut offsets = Vec::with_capacity(relocate.len());
    for &i in relocate {
        cur = round_up(cur, sec_align.max(image.shdrs[i].addralign.max(1)));
        offsets.push(cur);
        cur += section_len(image, i);
    }
    (offsets, cur)
}

/// Move the `relocate`d sections to their assigned spots in the new region
/// (file offset `region_off + rel`, address `region_vaddr + rel`). Moving a
/// section corrupts anything that referenced its old address by value. DT_*
/// tags and segments are fixed via the returned records, so refuse when
/// relocations or symbols point into a moved section.
fn place_relocated(
    image: &mut ElfImage<'_>,
    relocate: &[usize],
    region_offsets: &[u64],
    region_off: u64,
    region_vaddr: u64,
) -> Result<Vec<MovedSection>> {
    let ranges: Vec<Span> = relocate
        .iter()
        .filter(|&&i| image.shdrs[i].addr != 0)
        .map(|&i| {
            Span::new(
                image.shdrs[i].addr,
                image.shdrs[i].addr.saturating_add(image.shdrs[i].size),
            )
        })
        .collect();
    assert_no_address_refs(image, &ranges)?;

    let mut moves = Vec::with_capacity(relocate.len());
    for (&i, &rel) in relocate.iter().zip(region_offsets) {
        let len = section_len(image, i);
        let s = &mut image.shdrs[i];
        moves.push(MovedSection {
            old_addr: s.addr,
            old_size: s.size,
            new_addr: region_vaddr.saturating_add(rel),
        });
        s.offset = region_off.saturating_add(rel);
        s.addr = region_vaddr.saturating_add(rel);
        s.size = len;
    }
    Ok(moves)
}

/// True if any fixed-stride record in `sec` has its `width`-byte field at
/// offset `fo` satisfying `pred`.
fn any_field(
    image: &ElfImage<'_>,
    sec: usize,
    stride: usize,
    fo: usize,
    width: usize,
    pred: impl Fn(u64) -> bool,
) -> bool {
    let e = image.enc.endian;
    image.section_data[sec].chunks_exact(stride).any(|r| {
        let v = match width {
            8 => e.read_u64(r, fo),
            _ => u64::from(e.read_u32(r, fo)),
        };
        pred(v)
    })
}

/// Whether any relocation target (`r_offset`) or symbol value (`st_value`)
/// lands inside one of `ranges`. Only loaded tables matter at runtime;
/// `.symtab` and friends are not mapped and legitimately carry stale
/// `STT_SECTION` values after a move.
fn has_address_refs(image: &ElfImage<'_>, ranges: &[Span]) -> bool {
    address_ref_section(image, ranges).is_some()
}

/// The first loaded table with a relocation target or symbol value inside one
/// of `ranges`.
fn address_ref_section(image: &ElfImage<'_>, ranges: &[Span]) -> Option<usize> {
    if ranges.is_empty() {
        return None;
    }
    let hits = |v: u64| ranges.iter().any(|r| r.holds(v));
    let elf64 = image.enc.class == ir::Class::Elf64;
    let ptr = if elf64 { 8 } else { 4 };
    // r_offset is the first field of Elf_Rel/Elf_Rela. st_value sits at offset
    // 8 (Elf64_Sym) or 4 (Elf32_Sym).
    let (rel_stride, rela_stride) = if elf64 { (16, 24) } else { (8, 12) };
    let (sym_stride, sym_off) = if elf64 { (24, 8) } else { (16, 4) };

    (0..image.shdrs.len()).find(|&i| {
        let s = &image.shdrs[i];
        if s.flags & shf::ALLOC == 0 || s.size == 0 {
            return false;
        }
        match s.sh_type {
            sht::RELA => any_field(image, i, rela_stride, 0, ptr, hits),
            sht::REL => any_field(image, i, rel_stride, 0, ptr, hits),
            sht::DYNSYM | sht::SYMTAB => any_field(image, i, sym_stride, sym_off, ptr, hits),
            _ => false,
        }
    })
}

/// Error if [`has_address_refs`] holds.
fn assert_no_address_refs(image: &ElfImage<'_>, ranges: &[Span]) -> Result<()> {
    if let Some(i) = address_ref_section(image, ranges) {
        return Err(Error::Unsupported(format!(
            "cannot relocate a section referenced at its address by {}",
            image.section_name(i).unwrap_or("?")
        )));
    }
    Ok(())
}

fn set_segment(p: &mut Phdr, off: u64, addr: u64, size: u64) {
    p.offset = off;
    p.vaddr = addr;
    p.paddr = addr;
    p.filesz = size;
    p.memsz = size;
}

/// Span sections `first..=last` (in address order) as one segment.
fn span_sections(image: &ElfImage<'_>, first: usize, last: usize) -> (u64, u64, u64) {
    let a = &image.shdrs[first];
    let end = image.shdrs[last]
        .offset
        .saturating_add(image.shdrs[last].size);
    (a.offset, a.addr, end.saturating_sub(a.offset))
}

/// Re-point `PT_PHDR` (at `phdr_vaddr`, if it moved) and every segment that
/// framed a relocated section; split note segments over both moved and retained
/// notes, adding the retained half as a new entry. `extra` is the number of
/// segments the caller is about to add, so `PT_PHDR` gets the final table size.
fn sync_segments(
    image: &mut ElfImage<'_>,
    relocate: &[usize],
    follows: &[Follow],
    phdr_vaddr: Option<u64>,
    extra: usize,
) {
    sync_phdr_segment(image, phdr_vaddr, extra);
    let mut added = Vec::new();
    // One `Follow` per segment, in table order.
    for (pi, &kept_or_moved) in follows.iter().enumerate() {
        if matches!(image.phdrs[pi].p_type, ir::pt::LOAD | ir::pt::PHDR) {
            continue;
        }
        let p = &image.phdrs[pi];
        let (p_type, flags, align) = (p.p_type, p.flags, p.align);
        // The ld-cache note's placeholder carries no data until the note moves.
        let placeholder = p_type == ir::pt::NOTE && p.filesz == 0;
        let note = relocate
            .iter()
            .copied()
            .find(|&i| image.section_name(i) == Some(".note.nixos.ldcache"));
        let follow = match kept_or_moved {
            Follow::Kept if placeholder => note.map_or(Follow::Kept, Follow::Section),
            f => f,
        };
        match follow {
            Follow::Section(i) => {
                let (off, addr, size) = span_sections(image, i, i);
                set_segment(&mut image.phdrs[pi], off, addr, size);
            }
            Follow::Notes { first, last } => {
                let (off, addr, size) = span_sections(image, first, last);
                set_segment(&mut image.phdrs[pi], off, addr, size);
            }
            Follow::Split {
                first,
                last,
                first_kept,
                last_kept,
            } => {
                let (off, addr, size) = span_sections(image, first, last);
                set_segment(&mut image.phdrs[pi], off, addr, size);
                let (off, addr, size) = span_sections(image, first_kept, last_kept);
                added.push(Phdr {
                    p_type,
                    flags,
                    offset: off,
                    vaddr: addr,
                    paddr: addr,
                    filesz: size,
                    memsz: size,
                    align,
                });
            }
            Follow::Kept => {}
        }
    }
    image.phdrs.extend(added);
}

/// Point `PT_PHDR` at the program header table: `e_phoff`, `phdr_vaddr` when it
/// moved, and room for `extra` more entries.
fn sync_phdr_segment(image: &mut ElfImage<'_>, phdr_vaddr: Option<u64>, extra: usize) {
    let Some(i) = image.phdrs.iter().position(|p| p.p_type == ir::pt::PHDR) else {
        return;
    };
    let len = (image.phdrs.len() + extra) as u64 * u64::from(image.ehdr.phentsize);
    let p = &mut image.phdrs[i];
    p.offset = image.ehdr.phoff;
    if let Some(v) = phdr_vaddr {
        p.vaddr = v;
        p.paddr = v;
    }
    p.filesz = len;
    p.memsz = len;
}

/// Rebase the address-valued dynamic tags that point into a relocated section,
/// then refresh `DT_STRSZ`. The tag set mirrors glibc's `ADJUST_DYN_INFO` plus the
/// init/fini and array pointers: anything the loader treats as an address. By
/// keying on the old address range rather than a section name, every moved
/// section is handled, not just the few an operation is known to touch.
fn fixup_dynamic_addrs(image: &mut ElfImage<'_>, moves: &[MovedSection]) {
    const ADDR_TAGS: &[i64] = &[
        ir::dt::HASH,
        ir::dt::PLTGOT,
        ir::dt::STRTAB,
        ir::dt::SYMTAB,
        ir::dt::RELA,
        ir::dt::REL,
        ir::dt::JMPREL,
        ir::dt::VERSYM,
        ir::dt::VERNEED,
        ir::dt::VERDEF,
        ir::dt::GNU_HASH,
        ir::dt::RELR,
        ir::dt::INIT,
        ir::dt::FINI,
        ir::dt::INIT_ARRAY,
        ir::dt::FINI_ARRAY,
        ir::dt::PREINIT_ARRAY,
        ir::dt::MIPS_XHASH,
    ];
    for d in &mut image.dynamic {
        if !ADDR_TAGS.contains(&d.tag) {
            continue;
        }
        if let Some(m) = moves
            .iter()
            .find(|m| d.val >= m.old_addr && d.val < m.old_addr + m.old_size)
        {
            d.val = m.new_addr.saturating_add(d.val - m.old_addr);
        }
    }
    fixup_mips_rld_map_rel(image);
    // DT_STRSZ tracks the .dynstr size, the one string table that can grow.
    if let Some(size) = image.find_section(".dynstr").map(|i| image.shdrs[i].size) {
        for d in &mut image.dynamic {
            if d.tag == ir::dt::STRSZ {
                d.val = size;
            }
        }
    }
}

/// `DT_MIPS_RLD_MAP_REL` holds the offset from the tag's own in-memory address to
/// .`rld_map` debug pointer, so it must be recomputed whenever .dynamic or
/// .`rld_map` moves. Absent .`rld_map`, mirror patchelf and store 0.
fn fixup_mips_rld_map_rel(image: &mut ElfImage<'_>) {
    if !image
        .dynamic
        .iter()
        .any(|d| d.tag == ir::dt::MIPS_RLD_MAP_REL)
    {
        return;
    }
    let stride = codec::dyn_size(image.enc.class) as u64;
    let dyn_addr = dyn_idx(image).map_or(0, |i| image.shdrs[i].addr);
    let rld = image.find_section(".rld_map").map(|i| image.shdrs[i].addr);
    let mask = if image.enc.class == ir::Class::Elf32 {
        0xffff_ffff
    } else {
        u64::MAX
    };
    for (i, d) in image.dynamic.iter_mut().enumerate() {
        if d.tag == ir::dt::MIPS_RLD_MAP_REL {
            d.val = rld.map_or(0, |r| {
                r.wrapping_sub(i as u64 * stride).wrapping_sub(dyn_addr) & mask
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ALIGN, within_budget};

    /// A relayout may copy every moved section once, add its headers and pad
    /// to the alignment; a file that grows beyond that is refused.
    #[test]
    fn budget_tracks_the_input_plus_what_is_copied() {
        let page = 0x1000;
        assert!(within_budget(1000, 0, 100, 1000, page));
        assert!(within_budget(
            1000,
            500,
            100,
            1000 + 500 + 100 + MAX_ALIGN,
            page
        ));
        assert!(!within_budget(1000, 500, 100, 1 << 30, page));
        assert!(!within_budget(1000, 0, 0, u64::MAX, page));
        // Saturates instead of wrapping into a small budget.
        assert!(within_budget(
            u64::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX,
            u64::MAX
        ));
    }
}
