//! Render the output file from an ordered list of owned spans: the ELF header,
//! the program and section header tables, and each section's data, placed at
//! the offsets the layout engine assigned. Gaps are copied verbatim from the
//! input at `output offset - shift` (`shift` is 0 for the append layout), so
//! unchanged bytes (.text, padding, the stale image of a relocated section)
//! survive without being enumerated. Anything not backed by the input stays
//! zero. Overlapping spans signal an inconsistent layout and are rejected.

use std::borrow::Cow;
use std::io::Write;

use crate::codec;
use crate::error::{Error, Result};
use crate::ir::{ElfImage, sht, usize_at};

/// How the output relates to the input file.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Placement {
    /// Size of the output file.
    pub total: u64,
    /// Every original byte appears this much later in the output (0 unless
    /// the whole file was shifted).
    pub shift: u64,
    /// Input bytes from this offset on (a trailing overlay) are not copied
    /// where they were: they are written last, ending at `total`, so tools
    /// that seek back from EOF keep finding them.
    pub tail: Option<u64>,
}

/// A changed region placed at `at` in the output.
struct Span<'a> {
    at: u64,
    bytes: Cow<'a, [u8]>,
}

/// Encode the headers and section data into placed spans. The layout engine
/// must already have assigned every offset and synced section sizes. A region
/// that already matches the input is dropped: the gap copy reproduces it, so
/// the resulting spans are exactly the file's delta from the original.
fn owned_spans<'a>(image: &'a ElfImage<'_>, original: &[u8], shift: u64) -> Result<Vec<Span<'a>>> {
    let enc = image.enc;
    let mut spans = Vec::new();
    let mut push = |at: u64, bytes: Cow<'a, [u8]>| {
        let unchanged = at >= shift
            && original.get(usize_at(at - shift)..usize_at(at - shift) + bytes.len())
                == Some(bytes.as_ref());
        if bytes.is_empty() || unchanged {
            return;
        }
        spans.push(Span { at, bytes });
    };

    let mut ehdr = Vec::new();
    codec::write_ehdr(
        enc,
        &image.ehdr,
        image.phdrs.len(),
        image.shdrs.len(),
        &mut ehdr,
    )?;
    push(0, Cow::Owned(ehdr));

    let mut pht = Vec::new();
    for p in &image.phdrs {
        codec::write_phdr(enc, p, &mut pht)?;
    }
    push(image.ehdr.phoff, Cow::Owned(pht));

    let mut sht = Vec::new();
    for s in &image.shdrs {
        codec::write_shdr(enc, s, &mut sht)?;
    }
    push(image.ehdr.shoff, Cow::Owned(sht));

    for (s, data) in image.shdrs.iter().zip(&image.section_data) {
        if s.sh_type == sht::NOBITS {
            continue;
        }
        if data.len() as u64 != s.size {
            return Err(Error::Serialize(format!(
                "section size {} != header {}; layout not applied",
                data.len(),
                s.size
            )));
        }
        // A section still borrowed from the input at its original offset is
        // reproduced byte-for-byte by the gap copy, so it is not a delta. Skip
        // it by pointer identity, avoiding the memcmp push() runs otherwise.
        if let Cow::Borrowed(slice) = data
            && s.offset >= shift
            && borrowed_offset(slice, original) == Some(s.offset - shift)
        {
            continue;
        }
        push(s.offset, Cow::Borrowed(data.as_ref()));
    }
    Ok(spans)
}

/// If `slice` points inside `original`, return its byte offset there.
fn borrowed_offset(slice: &[u8], original: &[u8]) -> Option<u64> {
    let base = original.as_ptr() as usize;
    let p = slice.as_ptr() as usize;
    (p >= base && p + slice.len() <= base + original.len()).then(|| (p - base) as u64)
}

/// Stream the output front to back: changed spans at their offsets, original
/// bytes (or zero past the input end) in between. No seeking required.
pub(crate) fn write_to(
    image: &ElfImage<'_>,
    original: &[u8],
    total: u64,
    out: &mut dyn Write,
) -> Result<()> {
    write_placed(
        image,
        original,
        &Placement {
            total,
            ..Placement::default()
        },
        out,
    )
}

/// Stream the output described by `placement`: every original byte appears
/// `shift` later, leaving `[0, shift)` for content the layout engine placed
/// there, and the input's tail (if any) moves to the end of the file.
pub(crate) fn write_placed(
    image: &ElfImage<'_>,
    original: &[u8],
    placement: &Placement,
    out: &mut dyn Write,
) -> Result<()> {
    let Placement { total, shift, tail } = *placement;
    let orig_len = original.len() as u64;
    let tail_len = tail.map_or(0, |t| orig_len.saturating_sub(t));
    let tail_at = total.saturating_sub(tail_len);

    let mut spans = owned_spans(image, original, shift)?;
    if let Some(t) = tail {
        spans.push(Span {
            at: tail_at,
            bytes: Cow::Borrowed(&original[usize_at(t)..]),
        });
    }
    spans.sort_by_key(|s| s.at);

    let io = |r: std::io::Result<()>| r.map_err(|e| Error::Serialize(e.to_string()));
    let zero_fill = |out: &mut dyn Write, mut len: u64| -> Result<()> {
        let zeros = [0u8; 4096];
        while len > 0 {
            let n = len.min(zeros.len() as u64);
            io(out.write_all(&zeros[..usize_at(n)]))?;
            len -= n;
        }
        Ok(())
    };
    // Emit `[at, at+len)` from the shifted original, zero-filling everything
    // the input does not back (below `shift`, past its end, and where its tail
    // used to be before moving to the end).
    let backed = tail.unwrap_or(orig_len);
    let fill = |out: &mut dyn Write, at: u64, len: u64| -> Result<()> {
        let lead = shift.saturating_sub(at).min(len);
        zero_fill(out, lead)?;
        let start = (at + lead).saturating_sub(shift).min(backed);
        let avail = (backed - start).min(len - lead);
        io(out.write_all(&original[usize_at(start)..usize_at(start + avail)]))?;
        zero_fill(out, len - lead - avail)
    };

    let mut cur = 0u64;
    for s in &spans {
        let len = s.bytes.len() as u64;
        if s.at < cur {
            return Err(Error::Serialize(format!(
                "overlapping span at offset {}",
                s.at
            )));
        }
        if s.at + len > total {
            return Err(Error::Serialize(format!(
                "span at {} extends past file end {total}",
                s.at
            )));
        }
        if s.at > cur {
            fill(out, cur, s.at - cur)?;
        }
        io(out.write_all(&s.bytes))?;
        cur = s.at + len;
    }
    if total > cur {
        fill(out, cur, total - cur)?;
    }
    Ok(())
}

/// Collect the streamed output into a buffer.
///
/// # Errors
/// Propagates any serialization error from [`write_to`].
pub fn write(image: &ElfImage<'_>, original: &[u8], total: u64) -> Result<Vec<u8>> {
    let mut buf = Vec::with_capacity(crate::ir::try_usize(total)?);
    write_to(image, original, total, &mut buf)?;
    Ok(buf)
}
