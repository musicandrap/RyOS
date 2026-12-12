use alloc::{boxed::Box, sync::Arc, vec::Vec};
use core::slice::{from_raw_parts, from_raw_parts_mut};
use xmas_elf::reader::Reader;

use super::vfs::File;

/// Enough for both the ELF64 header and Linux's bounded shebang probe.
const EXEC_PREFIX_LEN: usize = 256;
/// A valid program-header table is normally only a few KiB.  Bounding hostile
/// header arithmetic keeps exec metadata allocation independent of ELF size.
const MAX_PROGRAM_HEADERS_BYTES: usize = 1024 * 1024;
/// Linux limits an interpreter pathname to a page; larger PT_INTERP payloads
/// are malformed and must not make us copy an arbitrary part of a large ELF.
const MAX_INTERP_BYTES: usize = 4096;

struct StableRegion {
    file_offset: usize,
    bytes: StableBytes,
}

/// xmas-elf casts returned bytes directly to ELF structs and therefore also
/// requires natural alignment.  A `Box<[u8]>` is stable but only promises
/// byte alignment; backing with u64 words preserves both address stability and
/// the alignment required by ELF32/ELF64 headers.
struct StableBytes {
    words: Box<[u64]>,
    len: usize,
}

impl StableBytes {
    fn new_zeroed(len: usize) -> Result<Self, ()> {
        let words_len = len.checked_add(7).ok_or(())? / 8;
        let mut words = Vec::new();
        words.try_reserve_exact(words_len).map_err(|_| ())?;
        words.resize(words_len, 0);
        Ok(Self {
            words: words.into_boxed_slice(),
            len,
        })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `words` owns at least ceil(len / 8) initialized bytes and is
        // immutable after construction; the returned lifetime is tied to self.
        unsafe { from_raw_parts(self.words.as_ptr().cast::<u8>(), self.len) }
    }

    fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: construction has exclusive access to the owned word buffer.
        unsafe { from_raw_parts_mut(self.words.as_mut_ptr().cast::<u8>(), self.len) }
    }
}

/// Stable, bounded backing for xmas-elf during exec.
///
/// xmas-elf's `Reader` returns references that live as long as the reader, so a
/// cache that grows or replaces buffers from `read(&self, ..)` is unsound.  We
/// instead read the small immutable set used by the loader up front: the file
/// prefix, the complete program-header table, and each PT_INTERP payload.  The
/// potentially huge PT_LOAD contents remain file-backed and are faulted through
/// the ordinary page cache; no temporary kernel mapping or TLB shootdown occurs.
pub struct ExecFileReader {
    file_len: usize,
    regions: Vec<StableRegion>,
}

impl ExecFileReader {
    pub fn new(target_file: Arc<dyn File>) -> Result<Self, ()> {
        let inode = target_file.inode().map_err(|_| ())?;
        let file_len = inode.getattr().st_size as usize;
        let prefix_len = file_len.min(EXEC_PREFIX_LEN);
        let prefix = read_exact(&inode, 0, prefix_len)?;
        let mut reader = Self {
            file_len,
            regions: Vec::with_capacity(3),
        };

        // Scripts and invalid executables still need their prefix exposed so
        // the caller can perform shebang detection and return ENOEXEC cleanly.
        let elf_layout = parse_elf_layout(prefix.as_slice())?;
        reader.regions.push(StableRegion {
            file_offset: 0,
            bytes: prefix,
        });

        let Some((class, ph_offset, ph_entry_size, ph_count)) = elf_layout else {
            return Ok(reader);
        };
        let ph_bytes = ph_entry_size.checked_mul(ph_count).ok_or(())?;
        if ph_bytes > MAX_PROGRAM_HEADERS_BYTES {
            return Err(());
        }
        let ph_end = ph_offset.checked_add(ph_bytes).ok_or(())?;
        if ph_count != 0 && (ph_offset == 0 || ph_end > file_len) {
            return Err(());
        }
        if ph_bytes == 0 {
            return Ok(reader);
        }

        let program_headers = read_exact(&inode, ph_offset, ph_bytes)?;
        let mut interp_ranges = Vec::new();
        for index in 0..ph_count {
            let start = index.checked_mul(ph_entry_size).ok_or(())?;
            let entry = &program_headers.as_slice()[start..start + ph_entry_size];
            if read_u32(entry, 0)? != 3 {
                continue;
            }
            let (offset, size) = match class {
                1 => (read_u32(entry, 4)? as usize, read_u32(entry, 16)? as usize),
                2 => (read_u64(entry, 8)? as usize, read_u64(entry, 32)? as usize),
                _ => return Err(()),
            };
            if size > MAX_INTERP_BYTES || offset.checked_add(size).ok_or(())? > file_len {
                return Err(());
            }
            if size != 0 {
                interp_ranges.push((offset, size));
            }
        }
        reader.regions.push(StableRegion {
            file_offset: ph_offset,
            bytes: program_headers,
        });
        for (offset, size) in interp_ranges {
            reader.regions.push(StableRegion {
                file_offset: offset,
                bytes: read_exact(&inode, offset, size)?,
            });
        }
        Ok(reader)
    }
}

impl Reader for ExecFileReader {
    fn len(&self) -> usize {
        self.file_len
    }

    fn read(&self, offset: usize, len: usize) -> &[u8] {
        let Some(end) = offset.checked_add(len) else {
            return &[];
        };
        if end > self.file_len {
            return &[];
        }
        if len == 0 {
            return &[];
        }
        for region in &self.regions {
            let region_end = region.file_offset + region.bytes.len;
            if offset >= region.file_offset && end <= region_end {
                let local = offset - region.file_offset;
                return &region.bytes.as_slice()[local..local + len];
            }
        }
        // All loader accesses are predeclared above.  An empty slice lets the
        // parser reject an unsupported metadata access without exposing stale
        // or fabricated bytes.
        &[]
    }
}

fn read_exact(
    inode: &Arc<dyn super::vfs::Inode>,
    offset: usize,
    len: usize,
) -> Result<StableBytes, ()> {
    let mut bytes = StableBytes::new_zeroed(len)?;
    let mut filled = 0;
    while filled < len {
        let current = offset.checked_add(filled).ok_or(())?;
        // Exec metadata must observe the same coherent file image as ordinary
        // reads and executable page faults.  Fresh linker output (especially
        // MAP_SHARED output) may still live in FilePageCache while its ext4
        // BlockCache/device image is older.  Bypassing that cache turns a valid
        // just-built ELF into ENOEXEC.  Filesystems without a page cache retain
        // their direct read path.
        let got = if inode.cache().is_some() {
            inode
                .clone()
                .cache_read_at(current, &mut bytes.as_mut_slice()[filled..])
        } else {
            inode.read_at(current, &mut bytes.as_mut_slice()[filled..])
        }
        .map_err(|_| ())?;
        if got == 0 || got > len - filled {
            return Err(());
        }
        filled += got;
    }
    Ok(bytes)
}

/// Return ELF class and program-header layout, or None for a non-ELF prefix.
fn parse_elf_layout(prefix: &[u8]) -> Result<Option<(u8, usize, usize, usize)>, ()> {
    if prefix.len() < 4 || &prefix[..4] != b"\x7fELF" {
        return Ok(None);
    }
    if prefix.len() < 6 || prefix[5] != 1 {
        return Err(());
    }
    let class = prefix[4];
    let (header_size, ph_offset, ph_entry_size, ph_count, native_entry_size, ph_align) = match class
    {
        1 => (
            52,
            read_u32(prefix, 28)? as usize,
            read_u16(prefix, 42)? as usize,
            read_u16(prefix, 44)? as usize,
            32,
            4,
        ),
        2 => (
            64,
            read_u64(prefix, 32)? as usize,
            read_u16(prefix, 54)? as usize,
            read_u16(prefix, 56)? as usize,
            56,
            8,
        ),
        _ => return Err(()),
    };
    // xmas-elf advances by e_phentsize and then casts each returned address to
    // a naturally aligned native header.  The ABI-defined size is therefore
    // required exactly; accepting a larger odd stride could turn the second
    // header into an unaligned reference and panic inside `zero::read`.
    if prefix.len() < header_size
        || (ph_count != 0 && (ph_entry_size != native_entry_size || ph_offset % ph_align != 0))
    {
        return Err(());
    }
    Ok(Some((class, ph_offset, ph_entry_size, ph_count)))
}

fn read_u16(bytes: &[u8], offset: usize) -> Result<u16, ()> {
    let raw: [u8; 2] = bytes
        .get(offset..offset + 2)
        .ok_or(())?
        .try_into()
        .map_err(|_| ())?;
    Ok(u16::from_le_bytes(raw))
}

fn read_u32(bytes: &[u8], offset: usize) -> Result<u32, ()> {
    let raw: [u8; 4] = bytes
        .get(offset..offset + 4)
        .ok_or(())?
        .try_into()
        .map_err(|_| ())?;
    Ok(u32::from_le_bytes(raw))
}

fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, ()> {
    let raw: [u8; 8] = bytes
        .get(offset..offset + 8)
        .ok_or(())?
        .try_into()
        .map_err(|_| ())?;
    Ok(u64::from_le_bytes(raw))
}
