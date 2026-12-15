//! Arch-agnostic ELF model: fields widened to 64-bit, native endianness.
//! Class/byte order recorded only so the serializer can re-encode.

use crate::error::{Error, Result};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Elf32,
    Elf64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Endian {
    Little,
    Big,
}

/// Fixed-width integer access into a byte buffer in this byte order. Panics on
/// out-of-bounds, matching slice indexing; callers stay within sized records.
impl Endian {
    #[must_use]
    pub(crate) fn read_u32(self, b: &[u8], o: usize) -> u32 {
        let a = b[o..o + 4].try_into().unwrap();
        match self {
            Endian::Big => u32::from_be_bytes(a),
            Endian::Little => u32::from_le_bytes(a),
        }
    }

    #[must_use]
    pub(crate) fn read_u64(self, b: &[u8], o: usize) -> u64 {
        let a = b[o..o + 8].try_into().unwrap();
        match self {
            Endian::Big => u64::from_be_bytes(a),
            Endian::Little => u64::from_le_bytes(a),
        }
    }

    pub(crate) fn write_u16(self, b: &mut [u8], o: usize, v: u16) {
        let a = match self {
            Endian::Big => v.to_be_bytes(),
            Endian::Little => v.to_le_bytes(),
        };
        b[o..o + 2].copy_from_slice(&a);
    }

    pub(crate) fn write_u32(self, b: &mut [u8], o: usize, v: u32) {
        let a = match self {
            Endian::Big => v.to_be_bytes(),
            Endian::Little => v.to_le_bytes(),
        };
        b[o..o + 4].copy_from_slice(&a);
    }

    pub(crate) fn write_u64(self, b: &mut [u8], o: usize, v: u64) {
        let a = match self {
            Endian::Big => v.to_be_bytes(),
            Endian::Little => v.to_le_bytes(),
        };
        b[o..o + 8].copy_from_slice(&a);
    }
}

/// Page size of the architecture `machine` codes as (the smallest one, where
/// it varies). The layout engine shifts and rounds by whole pages of this size,
/// matching what the kernel maps; a segment's `p_align` is only a linker hint
/// and may be larger.
#[must_use]
pub fn page_size(machine: u16) -> u64 {
    // Mirrors patchelf/gold: these architectures ship with 64 KiB pages.
    const EM_PPC: u16 = 20;
    const EM_PPC64: u16 = 21;
    const EM_AARCH64: u16 = 183;
    const EM_MIPS: u16 = 8;
    match machine {
        EM_PPC | EM_PPC64 | EM_AARCH64 | EM_MIPS => 0x1_0000,
        _ => 0x1000,
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Encoding {
    pub class: Class,
    pub endian: Endian,
}

#[derive(Debug, Clone)]
pub struct Ehdr {
    pub e_type: u16,
    pub machine: u16,
    pub version: u32,
    pub entry: u64,
    pub phoff: u64,
    pub shoff: u64,
    pub flags: u32,
    pub ehsize: u16,
    pub phentsize: u16,
    pub shentsize: u16,
    /// Resolved section-name string-table index; widened to hold an
    /// `SHN_XINDEX` value taken from section 0's `sh_link`.
    pub shstrndx: u32,
    pub os_abi: u8,
    pub abi_version: u8,
    /// First 16 bytes verbatim; preserves padding/OS-specific bytes on re-encode.
    pub ident: [u8; 16],
}

#[derive(Debug, Clone)]
pub struct Phdr {
    pub p_type: u32,
    pub flags: u32,
    pub offset: u64,
    pub vaddr: u64,
    pub paddr: u64,
    pub filesz: u64,
    pub memsz: u64,
    pub align: u64,
}

#[derive(Debug, Clone)]
pub struct Shdr {
    pub name: u32,
    pub sh_type: u32,
    pub flags: u64,
    pub addr: u64,
    pub offset: u64,
    pub size: u64,
    pub link: u32,
    pub info: u32,
    pub addralign: u64,
    pub entsize: u64,
}

#[derive(Debug, Clone)]
pub struct DynEntry {
    pub tag: i64,
    pub val: u64,
}

pub mod sht {
    pub const PROGBITS: u32 = 1;
    pub const SYMTAB: u32 = 2;
    pub const STRTAB: u32 = 3;
    pub const RELA: u32 = 4;
    pub const DYNAMIC: u32 = 6;
    pub const NOTE: u32 = 7;
    pub const NOBITS: u32 = 8;
    pub const REL: u32 = 9;
    pub const DYNSYM: u32 = 11;
}

pub mod shf {
    pub const WRITE: u64 = 0x1;
    pub const ALLOC: u64 = 0x2;
    pub const EXECINSTR: u64 = 0x4;
    pub const TLS: u64 = 0x400;
}

pub mod et {
    pub const EXEC: u16 = 2;
    pub const DYN: u16 = 3;
}

pub mod pt {
    pub const NULL: u32 = 0;
    pub const LOAD: u32 = 1;
    pub const DYNAMIC: u32 = 2;
    pub const INTERP: u32 = 3;
    pub const NOTE: u32 = 4;
    pub const PHDR: u32 = 6;
    pub const GNU_STACK: u32 = 0x6474_e551;
    pub const MIPS_ABIFLAGS: u32 = 0x7000_0003;
}

pub mod pf {
    pub const X: u32 = 1;
    pub const W: u32 = 2;
    pub const R: u32 = 4;
}

pub mod df1 {
    pub const NODEFLIB: u64 = 0x800;
}

pub mod dt {
    pub const NULL: i64 = 0;
    pub const NEEDED: i64 = 1;
    pub const PLTGOT: i64 = 3;
    pub const HASH: i64 = 4;
    pub const STRTAB: i64 = 5;
    pub const SYMTAB: i64 = 6;
    pub const RELA: i64 = 7;
    pub const STRSZ: i64 = 10;
    pub const INIT: i64 = 12;
    pub const FINI: i64 = 13;
    pub const SONAME: i64 = 14;
    pub const RPATH: i64 = 15;
    pub const REL: i64 = 17;
    pub const JMPREL: i64 = 23;
    pub const INIT_ARRAY: i64 = 25;
    pub const FINI_ARRAY: i64 = 26;
    pub const PREINIT_ARRAY: i64 = 32;
    pub const RELR: i64 = 36;
    pub const VERDEF: i64 = 0x6fff_fffc;
    pub const DEBUG: i64 = 21;
    pub const RUNPATH: i64 = 29;
    pub const FLAGS_1: i64 = 0x6fff_fffb;
    pub const GNU_HASH: i64 = 0x6fff_fef5;
    pub const VERNEED: i64 = 0x6fff_fffe;
    pub const VERSYM: i64 = 0x6fff_fff0;
    // A run-time-loader-debug pointer stored as a signed offset from the tag's
    // own address, not as an absolute address; relayout must recompute it.
    pub const MIPS_RLD_MAP_REL: i64 = 0x7000_0035;
    pub const MIPS_XHASH: i64 = 0x7000_0036;
}

/// Section contents owned separately so ops can grow them without fighting
/// on-disk offsets; the layout engine assigns final offsets later.
#[derive(Debug, Clone)]
pub struct ElfImage<'a> {
    pub enc: Encoding,
    pub ehdr: Ehdr,
    pub phdrs: Vec<Phdr>,
    pub shdrs: Vec<Shdr>,
    /// Parallel to `shdrs`. Borrows the parsed input; ops clone on write.
    pub section_data: Vec<std::borrow::Cow<'a, [u8]>>,
    pub dynamic: Vec<DynEntry>,
    /// Dyn-string-table bytes recovered from `PT_DYNAMIC/PT_LOAD` when there is no
    /// `.dynstr` section (stripped section headers). Read-only fallback; the
    /// mutating ops still require real sections, as patchelf does.
    pub dynstr_fallback: Option<Vec<u8>>,
    /// Interpreter path recovered from `PT_INTERP` when there is no `.interp`
    /// section. Read-only fallback for stripped binaries.
    pub interp_fallback: Option<Vec<u8>>,
}

/// Convert a u64 ELF offset or size to a `usize` index. A value beyond `usize`,
/// only reachable on a 32-bit target, saturates so the subsequent bounds check
/// rejects it instead of wrapping.
#[must_use]
pub(crate) fn usize_at(x: u64) -> usize {
    usize::try_from(x).unwrap_or(usize::MAX)
}

/// Checked `u64`->`usize` for allocation sizes. On a 32-bit target a value
/// beyond the address space errors instead of saturating into a huge request.
pub(crate) fn try_usize(x: u64) -> Result<usize> {
    usize::try_from(x).map_err(|_| Error::Unsupported(format!("{x:#x} exceeds the address space")))
}

/// Read a NUL-terminated string starting at `off` in a string table.
#[must_use]
pub fn cstr(tab: &[u8], off: u64) -> Option<&str> {
    let tab = tab.get(usize_at(off)..)?;
    let end = tab.iter().position(|&b| b == 0).unwrap_or(tab.len());
    std::str::from_utf8(&tab[..end]).ok()
}

impl ElfImage<'_> {
    #[must_use]
    pub fn section_name(&self, idx: usize) -> Option<&str> {
        let strtab = self.section_data.get(self.ehdr.shstrndx as usize)?;
        cstr(strtab, u64::from(self.shdrs.get(idx)?.name))
    }

    #[must_use]
    pub fn find_section(&self, name: &str) -> Option<usize> {
        (0..self.shdrs.len()).find(|&i| self.section_name(i) == Some(name))
    }

    /// Dynamic info is keyed off the parsed array (segment-derived), not the
    /// presence of a section header, so stripped binaries still count.
    #[must_use]
    pub fn has_dynamic(&self) -> bool {
        !self.dynamic.is_empty()
    }

    /// Bytes of the dynamic string table: from the `.dynamic`-linked section
    /// when section headers exist, otherwise the segment-recovered fallback.
    #[must_use]
    pub fn dynstr(&self) -> Option<&[u8]> {
        if let Some(dyn_idx) = self.shdrs.iter().position(|s| s.sh_type == sht::DYNAMIC) {
            let link = self.shdrs[dyn_idx].link as usize;
            if self
                .shdrs
                .get(link)
                .is_some_and(|s| s.sh_type == sht::STRTAB)
            {
                return self.section_data.get(link).map(std::convert::AsRef::as_ref);
            }
        }
        self.dynstr_fallback.as_deref()
    }
}

#[cfg(test)]
mod codec_tests {
    use super::Endian;
    use proptest::prelude::*;

    fn endian(big: bool) -> Endian {
        if big { Endian::Big } else { Endian::Little }
    }

    proptest! {
        /// write then read is the identity at an arbitrary offset, and the
        /// surrounding sentinel bytes are left untouched (no over-wide write).
        #[test]
        fn u64_roundtrips(v: u64, big: bool, pad in 0usize..4) {
            let e = endian(big);
            let mut b = vec![0xAAu8; pad + 8 + pad];
            e.write_u64(&mut b, pad, v);
            prop_assert_eq!(e.read_u64(&b, pad), v);
            prop_assert!(b[..pad].iter().chain(&b[pad + 8..]).all(|&x| x == 0xAA));
        }

        #[test]
        fn u32_roundtrips(v: u32, big: bool, pad in 0usize..4) {
            let e = endian(big);
            let mut b = vec![0xAAu8; pad + 4 + pad];
            e.write_u32(&mut b, pad, v);
            prop_assert_eq!(e.read_u32(&b, pad), v);
            prop_assert!(b[..pad].iter().chain(&b[pad + 4..]).all(|&x| x == 0xAA));
        }

        #[test]
        fn u16_roundtrips(v: u16, big: bool, pad in 0usize..4) {
            let e = endian(big);
            let mut b = vec![0xAAu8; pad + 2 + pad];
            e.write_u16(&mut b, pad, v);
            let got = if big {
                u16::from_be_bytes([b[pad], b[pad + 1]])
            } else {
                u16::from_le_bytes([b[pad], b[pad + 1]])
            };
            prop_assert_eq!(got, v);
            prop_assert!(b[..pad].iter().chain(&b[pad + 2..]).all(|&x| x == 0xAA));
        }
    }
}
