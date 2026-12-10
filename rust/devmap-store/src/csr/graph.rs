//! Flat Compressed Sparse Row (CSR) Zero-Copy Graph Storage Engine.
//!
//! Provides sub-100ns outgoing edge traversal per hop using memory-mapped contiguous buffers.

use anyhow::{bail, Context, Result};
use std::fs::File;
use std::io::Write;
use std::path::Path;

pub const DC_GRAPH_MAGIC: &[u8; 8] = b"DCGRAPH1";
pub const DC_GRAPH_VERSION: u32 = 1;
pub const DC_GRAPH_VERSION_V2: u32 = 2;
pub const DC_V2_MAGIC: &[u8; 8] = b"DCV2EDGE";

/// Sentinel stored in v2 `edge_resolution` column when SQLite `resolution` was NULL.
pub const CSR_V2_NO_RESOLUTION: u32 = u32::MAX;

/// v2 flag: generation carries stored resolution labels (vs reconstructed).
pub const CSR_V2_FLAG_HAS_STORED_RESOLUTIONS: u32 = 1 << 0;
/// v2 flag: generation carries a serialized `AnalysisDisclosure` JSON payload.
pub const CSR_V2_FLAG_HAS_ANALYSIS: u32 = 1 << 1;
const CSR_V2_KNOWN_FLAGS: u32 = CSR_V2_FLAG_HAS_STORED_RESOLUTIONS | CSR_V2_FLAG_HAS_ANALYSIS;

/// Fixed-size 32-byte node metadata record.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct CsrNodeRecord {
    pub node_id: u32,
    pub kind: u16,
    pub flags: u16, // bit 0: entrypoint root, bit 1: test, bit 2: dirty, bit 3: exported
    pub out_degree: u32,
    pub _reserved: u32,
    pub name_hash: u64,
    pub file_path_hash: u64,
}

impl CsrNodeRecord {
    pub const FLAG_ENTRYPOINT: u16 = 1 << 0;
    pub const FLAG_TEST: u16 = 1 << 1;
    pub const FLAG_DIRTY: u16 = 1 << 2;
    pub const FLAG_EXPORTED: u16 = 1 << 3;

    pub fn is_entrypoint(&self) -> bool {
        (self.flags & Self::FLAG_ENTRYPOINT) != 0
    }

    pub fn is_test(&self) -> bool {
        (self.flags & Self::FLAG_TEST) != 0
    }

    pub fn is_dirty(&self) -> bool {
        (self.flags & Self::FLAG_DIRTY) != 0
    }
}

/// 80-byte header preceding CSR buffers.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsrHeader {
    pub magic: [u8; 8],
    pub version: u32,
    pub flags: u32,
    pub generation: u64,
    pub node_count: u64,
    pub edge_count: u64,
    pub nodes_offset: u64,
    pub row_offsets_offset: u64,
    pub col_indices_offset: u64,
    pub attributes_offset: u64,
}

/// Extended v2 header placed immediately after [`CsrHeader`] (at byte offset 80).
///
/// Stores offsets and counts for the deduplicated UTF-8 string pool, per-edge
/// rank/confidence columns in `EdgeOrder::ReadOrder`, bidirectional symbol and
/// file CSR adjacencies, and optional `AnalysisDisclosure` JSON payload.
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CsrV2Header {
    pub v2_magic: [u8; 8],
    pub v2_flags: u32,
    pub symbol_count: u32,
    pub file_count: u32,
    pub kind_count: u32,
    pub resolution_label_count: u32,
    pub _reserved: u32,
    pub confidence_mismatches: u64,

    pub string_pool_offset: u64,
    pub string_pool_len: u64,
    pub symbol_str_offsets_offset: u64,
    pub file_str_offsets_offset: u64,
    pub kind_str_offsets_offset: u64,
    pub resolution_str_offsets_offset: u64,

    pub edge_source_symbol_offset: u64,
    pub edge_target_symbol_offset: u64,
    pub edge_source_file_offset: u64,
    pub edge_target_file_offset: u64,
    pub edge_kind_offset: u64,
    pub edge_resolution_offset: u64,
    pub edge_confidence_bits_offset: u64,

    pub by_source_symbol_offsets_offset: u64,
    pub by_source_symbol_ids_offset: u64,
    pub by_target_symbol_offsets_offset: u64,
    pub by_target_symbol_ids_offset: u64,
    pub by_source_file_offsets_offset: u64,
    pub by_source_file_ids_offset: u64,
    pub by_target_file_offsets_offset: u64,
    pub by_target_file_ids_offset: u64,

    pub analysis_offset: u64,
    pub analysis_len: u64,
    /// Number of rows in SQLite's `paths` table when the sidecar was written
    /// (0 if not stamped). Checked on open so raw SQLite surgery deleting a
    /// `paths` row invalidates the sidecar and falls back to SQLite's refusal.
    pub db_paths_count: u64,
}

/// The mapped file changed after it was mapped: it was truncated, extended or
/// rewritten in place. A truncated mapping is `SIGBUS` on first touch, and an
/// in-place rewrite makes the boundaries checked at open stale, so the reader
/// refuses to be used rather than answer from either.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CsrFileChanged {
    pub mapped_len: u64,
    pub found_len: Option<u64>,
}

impl std::fmt::Display for CsrFileChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.found_len {
            Some(found) => write!(
                f,
                "the CSR graph file changed after it was mapped (mapped {} bytes, now {found} \
bytes or a newer modification time); reopen it",
                self.mapped_len
            ),
            None => write!(
                f,
                "the CSR graph file can no longer be examined after it was mapped (mapped {} \
bytes); reopen it",
                self.mapped_len
            ),
        }
    }
}

impl std::error::Error for CsrFileChanged {}

#[cfg(unix)]
struct RawMmap {
    ptr: *const u8,
    len: usize,
    /// The descriptor the mapping was made from, held so a later `fstat`
    /// describes this file and never whatever a name points at now.
    file: File,
    modified: Option<std::time::SystemTime>,
}

#[cfg(unix)]
impl RawMmap {
    fn map(file: File) -> Result<Self> {
        use std::os::unix::io::AsRawFd;
        let metadata = file.metadata()?;
        let len = metadata.len() as usize;
        if len == 0 {
            bail!("Cannot mmap empty CSR graph file");
        }
        let raw = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if raw == libc::MAP_FAILED {
            return Err(std::io::Error::last_os_error()).context("mmap failed");
        }
        Ok(Self {
            ptr: raw as *const u8,
            len,
            modified: metadata.modified().ok(),
            file,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }

    /// `fstat` on the held descriptor against what was mapped.
    fn recheck(&self) -> std::result::Result<(), CsrFileChanged> {
        let mapped_len = self.len as u64;
        let now = self.file.metadata().map_err(|_| CsrFileChanged {
            mapped_len,
            found_len: None,
        })?;
        if now.len() != mapped_len || now.modified().ok() != self.modified {
            return Err(CsrFileChanged {
                mapped_len,
                found_len: Some(now.len()),
            });
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for RawMmap {
    fn drop(&mut self) {
        if !self.ptr.is_null() && self.len > 0 {
            unsafe {
                let _ = libc::munmap(self.ptr as *mut libc::c_void, self.len);
            }
        }
    }
}

/// Bytes held in memory at an 8-byte boundary.
///
/// A `Vec<u8>` promises alignment 1, and the sections of a CSR file are read
/// through `u64` and `u32` pointers; the allocator usually happens to align a
/// large `Vec<u8>` but nothing guarantees it. Backing the copy with `u64`s
/// does.
struct AlignedBuffer {
    words: Vec<u64>,
    len: usize,
}

impl AlignedBuffer {
    fn copy_of(bytes: &[u8]) -> Self {
        let mut words = vec![0u64; bytes.len().div_ceil(8)];
        // SAFETY: `words` owns at least `bytes.len()` bytes, `u8` has alignment
        // 1, and the two allocations are distinct.
        unsafe {
            std::ptr::copy_nonoverlapping(
                bytes.as_ptr(),
                words.as_mut_ptr() as *mut u8,
                bytes.len(),
            );
        }
        Self {
            words,
            len: bytes.len(),
        }
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `len` bytes lie inside `words`, which is initialised.
        unsafe { std::slice::from_raw_parts(self.words.as_ptr() as *const u8, self.len) }
    }
}

enum StorageBackend {
    #[cfg(unix)]
    Mmap(RawMmap),
    Buffer(AlignedBuffer),
}

impl StorageBackend {
    fn as_slice(&self) -> &[u8] {
        match self {
            #[cfg(unix)]
            StorageBackend::Mmap(m) => m.as_slice(),
            StorageBackend::Buffer(b) => b.as_slice(),
        }
    }
}

struct CsrV2ReaderData {
    header: CsrV2Header,
    string_pool: *const u8,
    string_pool_len: usize,
    symbol_str_offsets: *const u32,
    file_str_offsets: *const u32,
    kind_str_offsets: *const u32,
    resolution_str_offsets: *const u32,
    kind_values: Vec<devmap_extract::model::EdgeKind>,
    resolution_kinds: Vec<devmap_resolve::model::ResolutionKind>,
    edge_source_symbol: *const u32,
    edge_target_symbol: *const u32,
    edge_source_file: *const u32,
    edge_target_file: *const u32,
    edge_kind: *const u32,
    edge_resolution: *const u32,
    edge_confidence_bits: *const u32,
    by_source_symbol_offsets: *const u32,
    by_source_symbol_ids: *const u32,
    by_target_symbol_offsets: *const u32,
    by_target_symbol_ids: *const u32,
    by_source_file_offsets: *const u32,
    by_source_file_ids: *const u32,
    by_target_file_offsets: *const u32,
    by_target_file_ids: *const u32,
    analysis_ptr: *const u8,
    analysis_len: usize,
}

/// Zero-copy CSR graph reader. Provides direct memory slice references with no deserialization.
pub struct CsrGraphReader {
    _storage: StorageBackend,
    header: CsrHeader,
    nodes: *const CsrNodeRecord,
    row_offsets: *const u64,
    col_indices: *const u32,
    attributes: *const u16,
    v2: Option<CsrV2ReaderData>,
}

// Safety: The memory buffer is immutable once loaded into CsrGraphReader.
unsafe impl Send for CsrGraphReader {}
unsafe impl Sync for CsrGraphReader {}

impl CsrGraphReader {
    /// Open a CSR graph binary from disk using OS memory mapping (mmap).
    pub fn open_mmap(path: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            let file = File::open(path)
                .with_context(|| format!("Failed to open CSR graph file: {:?}", path))?;
            let mmap = RawMmap::map(file)?;
            Self::from_backend(StorageBackend::Mmap(mmap))
        }
        #[cfg(not(unix))]
        {
            let bytes = std::fs::read(path)
                .with_context(|| format!("Failed to read CSR graph file: {:?}", path))?;
            Self::from_bytes(bytes)
        }
    }

    /// Load a CSR graph directly from an in-memory byte buffer (e.g., test or IPC).
    pub fn from_bytes(bytes: Vec<u8>) -> Result<Self> {
        Self::from_backend(StorageBackend::Buffer(AlignedBuffer::copy_of(&bytes)))
    }

    /// Validate everything the file says about itself before any pointer into
    /// it is made. After this returns `Ok`, every slice the accessors build is
    /// inside the mapping, aligned for its element type, and no longer than the
    /// edge array.
    fn from_backend(storage: StorageBackend) -> Result<Self> {
        let slice = storage.as_slice();
        let header_len = std::mem::size_of::<CsrHeader>();
        if slice.len() < header_len {
            bail!("Buffer too small for CSR header: {} bytes", slice.len());
        }

        // SAFETY: at least `size_of::<CsrHeader>()` bytes are readable (checked
        // above) and every bit pattern is a valid `CsrHeader` (integers and a
        // byte array); `read_unaligned` makes no alignment assumption.
        let header = unsafe { std::ptr::read_unaligned(slice.as_ptr() as *const CsrHeader) };
        if &header.magic != DC_GRAPH_MAGIC {
            bail!("Invalid CSR graph magic bytes");
        }
        if header.version != DC_GRAPH_VERSION && header.version != DC_GRAPH_VERSION_V2 {
            bail!("Unsupported CSR graph version: {}", header.version);
        }
        let is_v2 = header.version == DC_GRAPH_VERSION_V2;
        let min_section_offset = if is_v2 {
            header_len + std::mem::size_of::<CsrV2Header>()
        } else {
            header_len
        };
        if slice.len() < min_section_offset {
            bail!(
                "Buffer too small for CSR v{} header: {} bytes",
                header.version,
                slice.len()
            );
        }

        let n = usize::try_from(header.node_count)
            .context("CSR node count does not fit in this address space")?;
        let m = usize::try_from(header.edge_count)
            .context("CSR edge count does not fit in this address space")?;
        let rows = n
            .checked_add(1)
            .context("CSR node count leaves no room for the final row boundary")?;

        let base = slice.as_ptr() as usize;
        // One section: `count` elements of `size` bytes at `offset`, wholly inside
        // the file, past the header, and aligned for the element.
        let section =
            |name: &str, offset: u64, count: usize, size: usize, align: usize| -> Result<usize> {
                let offset = usize::try_from(offset)
                    .with_context(|| format!("CSR {name} offset {offset} does not fit"))?;
                let bytes = count.checked_mul(size).with_context(|| {
                    format!("CSR {name} section size overflows ({count} x {size})")
                })?;
                let end = offset
                    .checked_add(bytes)
                    .with_context(|| format!("CSR {name} section end overflows"))?;
                if end > slice.len() {
                    bail!(
                        "CSR {name} section ends at {end}, past the file length {}",
                        slice.len()
                    );
                }
                if offset < min_section_offset {
                    bail!(
                    "CSR {name} section at {offset} overlaps the {min_section_offset}-byte header"
                );
                }
                if base.wrapping_add(offset) % align != 0 {
                    bail!("CSR {name} section at {offset} is not aligned to {align} bytes");
                }
                Ok(offset)
            };
        let nodes_at = section(
            "nodes",
            header.nodes_offset,
            n,
            std::mem::size_of::<CsrNodeRecord>(),
            std::mem::align_of::<CsrNodeRecord>(),
        )?;
        let rows_at = section(
            "row offsets",
            header.row_offsets_offset,
            rows,
            std::mem::size_of::<u64>(),
            std::mem::align_of::<u64>(),
        )?;
        let cols_at = section(
            "column indices",
            header.col_indices_offset,
            m,
            std::mem::size_of::<u32>(),
            std::mem::align_of::<u32>(),
        )?;
        let attrs_at = section(
            "attributes",
            header.attributes_offset,
            m,
            std::mem::size_of::<u16>(),
            std::mem::align_of::<u16>(),
        )?;

        // The row boundaries are read at query time to slice the edge arrays,
        // so each must be in range and the sequence must not run backwards.
        // SAFETY: the section is in bounds and aligned (checked above) and every
        // bit pattern is a valid `u64`.
        let boundaries =
            unsafe { std::slice::from_raw_parts(slice.as_ptr().add(rows_at) as *const u64, rows) };
        let mut previous = 0u64;
        for (row, &boundary) in boundaries.iter().enumerate() {
            let in_order = if row == 0 {
                boundary == 0
            } else {
                boundary >= previous
            };
            if !in_order || boundary > header.edge_count {
                bail!("CSR row boundary {row} is {boundary}, which is out of order or past the {m} edges");
            }
            previous = boundary;
        }
        if previous != header.edge_count {
            bail!("CSR row boundaries end at {previous}, not at the {m} edges");
        }

        // SAFETY (the four pointers): each section was bounds-checked and
        // alignment-checked above, within the storage this reader owns.
        let nodes = unsafe { slice.as_ptr().add(nodes_at) as *const CsrNodeRecord };
        let row_offsets = unsafe { slice.as_ptr().add(rows_at) as *const u64 };
        let col_indices = unsafe { slice.as_ptr().add(cols_at) as *const u32 };
        let attributes = unsafe { slice.as_ptr().add(attrs_at) as *const u16 };

        let v2 = if is_v2 {
            // SAFETY: `slice.len() >= header_len + size_of::<CsrV2Header>()` was
            // checked above and every bit pattern is a valid `CsrV2Header`.
            let v2_header = unsafe {
                std::ptr::read_unaligned(slice.as_ptr().add(header_len) as *const CsrV2Header)
            };
            if &v2_header.v2_magic != DC_V2_MAGIC {
                bail!("Invalid CSR v2 magic bytes");
            }
            if (v2_header.v2_flags & !CSR_V2_KNOWN_FLAGS) != 0 {
                bail!("Unknown CSR v2 flags: {:#x}", v2_header.v2_flags);
            }
            if u64::from(v2_header.symbol_count) != header.node_count {
                bail!(
                    "CSR v2 symbol_count ({}) does not match header node_count ({})",
                    v2_header.symbol_count,
                    header.node_count
                );
            }
            let edge_count_u32 =
                u32::try_from(header.edge_count).context("CSR v2 edge count exceeds u32::MAX")?;
            let symbol_count = v2_header.symbol_count as usize;
            let file_count = v2_header.file_count as usize;
            let kind_count = v2_header.kind_count as usize;
            let res_count = v2_header.resolution_label_count as usize;
            let pool_len = usize::try_from(v2_header.string_pool_len)
                .context("CSR v2 string pool length does not fit")?;
            let analysis_len = usize::try_from(v2_header.analysis_len)
                .context("CSR v2 analysis length does not fit")?;

            let pool_at = section(
                "v2 string pool",
                v2_header.string_pool_offset,
                pool_len,
                1,
                1,
            )?;
            let sym_off_at = section(
                "v2 symbol string offsets",
                v2_header.symbol_str_offsets_offset,
                symbol_count
                    .checked_add(1)
                    .context("symbol offset count overflow")?,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let file_off_at = section(
                "v2 file string offsets",
                v2_header.file_str_offsets_offset,
                file_count
                    .checked_add(1)
                    .context("file offset count overflow")?,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let kind_off_at = section(
                "v2 kind string offsets",
                v2_header.kind_str_offsets_offset,
                kind_count
                    .checked_add(1)
                    .context("kind offset count overflow")?,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let res_off_at = section(
                "v2 resolution string offsets",
                v2_header.resolution_str_offsets_offset,
                res_count
                    .checked_add(1)
                    .context("resolution offset count overflow")?,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;

            let edge_src_sym_at = section(
                "v2 edge source_symbol",
                v2_header.edge_source_symbol_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let edge_dst_sym_at = section(
                "v2 edge target_symbol",
                v2_header.edge_target_symbol_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let edge_src_file_at = section(
                "v2 edge source_file",
                v2_header.edge_source_file_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let edge_dst_file_at = section(
                "v2 edge target_file",
                v2_header.edge_target_file_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let edge_kind_at = section(
                "v2 edge kind",
                v2_header.edge_kind_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let edge_res_at = section(
                "v2 edge resolution",
                v2_header.edge_resolution_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let edge_conf_at = section(
                "v2 edge confidence",
                v2_header.edge_confidence_bits_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;

            let by_src_sym_off_at = section(
                "v2 by_source_symbol offsets",
                v2_header.by_source_symbol_offsets_offset,
                symbol_count + 1,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let by_src_sym_ids_at = section(
                "v2 by_source_symbol ids",
                v2_header.by_source_symbol_ids_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let by_dst_sym_off_at = section(
                "v2 by_target_symbol offsets",
                v2_header.by_target_symbol_offsets_offset,
                symbol_count + 1,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let by_dst_sym_ids_at = section(
                "v2 by_target_symbol ids",
                v2_header.by_target_symbol_ids_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let by_src_file_off_at = section(
                "v2 by_source_file offsets",
                v2_header.by_source_file_offsets_offset,
                file_count + 1,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let by_src_file_ids_at = section(
                "v2 by_source_file ids",
                v2_header.by_source_file_ids_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let by_dst_file_off_at = section(
                "v2 by_target_file offsets",
                v2_header.by_target_file_offsets_offset,
                file_count + 1,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let by_dst_file_ids_at = section(
                "v2 by_target_file ids",
                v2_header.by_target_file_ids_offset,
                m,
                std::mem::size_of::<u32>(),
                std::mem::align_of::<u32>(),
            )?;
            let analysis_at = section(
                "v2 analysis json",
                v2_header.analysis_offset,
                analysis_len,
                1,
                1,
            )?;

            // Validate string pool is UTF-8 once, then validate every string offset table.
            let pool_bytes = &slice[pool_at..pool_at + pool_len];
            let pool_str =
                std::str::from_utf8(pool_bytes).context("CSR v2 string pool is not valid UTF-8")?;

            let validate_str_offsets = |name: &str, at: usize, count: usize| -> Result<&[u32]> {
                let offs = unsafe {
                    std::slice::from_raw_parts(slice.as_ptr().add(at) as *const u32, count + 1)
                };
                let mut prev = 0u32;
                for (i, &off) in offs.iter().enumerate() {
                    if i > 0 && off < prev {
                        bail!("CSR v2 {name} string offset {i} ({off}) is out of order (< {prev})");
                    }
                    let off_usize = off as usize;
                    if off_usize > pool_len || !pool_str.is_char_boundary(off_usize) {
                        bail!("CSR v2 {name} string offset {i} ({off}) is out of bounds or not a UTF-8 boundary");
                    }
                    prev = off;
                }
                Ok(offs)
            };

            let sym_offs = validate_str_offsets("symbol", sym_off_at, symbol_count)?;
            let _file_offs = validate_str_offsets("file", file_off_at, file_count)?;
            let kind_offs = validate_str_offsets("kind", kind_off_at, kind_count)?;
            let res_offs = validate_str_offsets("resolution", res_off_at, res_count)?;

            // Validate symbols are sorted in ascending byte order for binary search.
            let mut prev_sym: Option<&str> = None;
            for rank in 0..symbol_count {
                let s = &pool_str[sym_offs[rank] as usize..sym_offs[rank + 1] as usize];
                if let Some(prev) = prev_sym {
                    if s < prev {
                        bail!("CSR v2 symbols are not sorted in byte order at rank {rank}");
                    }
                }
                prev_sym = Some(s);
            }

            // Parse and validate all kind labels and resolution labels once.
            let mut kind_values = Vec::with_capacity(kind_count);
            for rank in 0..kind_count {
                let label = &pool_str[kind_offs[rank] as usize..kind_offs[rank + 1] as usize];
                let parsed = crate::edge_index::edge_kind_from_stored(label)
                    .map_err(|e| anyhow::anyhow!("CSR v2 invalid edge kind: {e}"))?;
                kind_values.push(parsed);
            }
            let mut resolution_kinds = Vec::with_capacity(res_count);
            for rank in 0..res_count {
                let label = &pool_str[res_offs[rank] as usize..res_offs[rank + 1] as usize];
                let parsed = crate::edge_index::resolution_kind_from_stored(label)
                    .map_err(|e| anyhow::anyhow!("CSR v2 invalid resolution kind: {e}"))?;
                resolution_kinds.push(parsed);
            }

            // Validate adjacency offset tables and edge id bounds.
            let validate_adj = |name: &str,
                                off_at: usize,
                                ranks: usize,
                                ids_at: usize|
             -> Result<()> {
                let offs = unsafe {
                    std::slice::from_raw_parts(slice.as_ptr().add(off_at) as *const u32, ranks + 1)
                };
                let mut prev = 0u32;
                for (r, &b) in offs.iter().enumerate() {
                    let ok = if r == 0 { b == 0 } else { b >= prev };
                    if !ok || b > edge_count_u32 {
                        bail!("CSR v2 {name} boundary {r} ({b}) is out of order or past {m} edges");
                    }
                    prev = b;
                }
                if prev != edge_count_u32 {
                    bail!("CSR v2 {name} boundaries end at {prev}, expected {m}");
                }
                let ids = unsafe {
                    std::slice::from_raw_parts(slice.as_ptr().add(ids_at) as *const u32, m)
                };
                for &eid in ids {
                    if eid >= edge_count_u32 {
                        bail!("CSR v2 {name} edge id {eid} out of bounds (>= {m})");
                    }
                }
                Ok(())
            };

            validate_adj(
                "by_source_symbol",
                by_src_sym_off_at,
                symbol_count,
                by_src_sym_ids_at,
            )?;
            validate_adj(
                "by_target_symbol",
                by_dst_sym_off_at,
                symbol_count,
                by_dst_sym_ids_at,
            )?;
            validate_adj(
                "by_source_file",
                by_src_file_off_at,
                file_count,
                by_src_file_ids_at,
            )?;
            validate_adj(
                "by_target_file",
                by_dst_file_off_at,
                file_count,
                by_dst_file_ids_at,
            )?;

            // Validate per-edge column rank bounds.
            let check_col =
                |name: &str, at: usize, limit: u32, allow_sentinel: bool| -> Result<()> {
                    let col = unsafe {
                        std::slice::from_raw_parts(slice.as_ptr().add(at) as *const u32, m)
                    };
                    for &val in col {
                        if allow_sentinel && val == CSR_V2_NO_RESOLUTION {
                            continue;
                        }
                        if val >= limit {
                            bail!("CSR v2 {name} rank {val} out of bounds (>= {limit})");
                        }
                    }
                    Ok(())
                };
            check_col(
                "source_symbol",
                edge_src_sym_at,
                v2_header.symbol_count,
                false,
            )?;
            check_col(
                "target_symbol",
                edge_dst_sym_at,
                v2_header.symbol_count,
                false,
            )?;
            check_col("source_file", edge_src_file_at, v2_header.file_count, false)?;
            check_col("target_file", edge_dst_file_at, v2_header.file_count, false)?;
            check_col("kind", edge_kind_at, v2_header.kind_count, false)?;
            check_col(
                "resolution",
                edge_res_at,
                v2_header.resolution_label_count,
                true,
            )?;

            if (v2_header.v2_flags & CSR_V2_FLAG_HAS_ANALYSIS) != 0 {
                let analysis_bytes = &slice[analysis_at..analysis_at + analysis_len];
                let _ = std::str::from_utf8(analysis_bytes)
                    .context("CSR v2 analysis payload is not valid UTF-8")?;
            }

            Some(CsrV2ReaderData {
                header: v2_header,
                string_pool: unsafe { slice.as_ptr().add(pool_at) },
                string_pool_len: pool_len,
                symbol_str_offsets: unsafe { slice.as_ptr().add(sym_off_at) as *const u32 },
                file_str_offsets: unsafe { slice.as_ptr().add(file_off_at) as *const u32 },
                kind_str_offsets: unsafe { slice.as_ptr().add(kind_off_at) as *const u32 },
                resolution_str_offsets: unsafe { slice.as_ptr().add(res_off_at) as *const u32 },
                kind_values,
                resolution_kinds,
                edge_source_symbol: unsafe { slice.as_ptr().add(edge_src_sym_at) as *const u32 },
                edge_target_symbol: unsafe { slice.as_ptr().add(edge_dst_sym_at) as *const u32 },
                edge_source_file: unsafe { slice.as_ptr().add(edge_src_file_at) as *const u32 },
                edge_target_file: unsafe { slice.as_ptr().add(edge_dst_file_at) as *const u32 },
                edge_kind: unsafe { slice.as_ptr().add(edge_kind_at) as *const u32 },
                edge_resolution: unsafe { slice.as_ptr().add(edge_res_at) as *const u32 },
                edge_confidence_bits: unsafe { slice.as_ptr().add(edge_conf_at) as *const u32 },
                by_source_symbol_offsets: unsafe {
                    slice.as_ptr().add(by_src_sym_off_at) as *const u32
                },
                by_source_symbol_ids: unsafe {
                    slice.as_ptr().add(by_src_sym_ids_at) as *const u32
                },
                by_target_symbol_offsets: unsafe {
                    slice.as_ptr().add(by_dst_sym_off_at) as *const u32
                },
                by_target_symbol_ids: unsafe {
                    slice.as_ptr().add(by_dst_sym_ids_at) as *const u32
                },
                by_source_file_offsets: unsafe {
                    slice.as_ptr().add(by_src_file_off_at) as *const u32
                },
                by_source_file_ids: unsafe { slice.as_ptr().add(by_src_file_ids_at) as *const u32 },
                by_target_file_offsets: unsafe {
                    slice.as_ptr().add(by_dst_file_off_at) as *const u32
                },
                by_target_file_ids: unsafe { slice.as_ptr().add(by_dst_file_ids_at) as *const u32 },
                analysis_ptr: unsafe { slice.as_ptr().add(analysis_at) },
                analysis_len,
            })
        } else {
            None
        };

        Ok(Self {
            _storage: storage,
            header,
            nodes,
            row_offsets,
            col_indices,
            attributes,
            v2,
        })
    }

    /// Whether the mapped file is still the one that was validated at open.
    ///
    /// The checks in [`Self::open_mmap`] hold for the bytes as they were. A file
    /// truncated afterwards is `SIGBUS` on the next touch, and one rewritten in
    /// place invalidates the checked row boundaries. Call this at the start of
    /// each query-level operation and reopen on `Err`; the accessors do not
    /// call it themselves, because an `fstat` per hop would cost more than the
    /// hop. It narrows the window and does not close it: a truncation between
    /// this check and the access that follows is still a signal, which only a
    /// reader that copies the file out (or never shares it with a writer)
    /// avoids. An in-memory reader never changes.
    pub fn ensure_unchanged(&self) -> std::result::Result<(), CsrFileChanged> {
        match &self._storage {
            #[cfg(unix)]
            StorageBackend::Mmap(mapped) => mapped.recheck(),
            StorageBackend::Buffer(_) => Ok(()),
        }
    }

    #[inline(always)]
    pub fn node_count(&self) -> usize {
        self.header.node_count as usize
    }

    #[inline(always)]
    pub fn edge_count(&self) -> usize {
        self.header.edge_count as usize
    }

    #[inline(always)]
    pub fn generation(&self) -> u64 {
        self.header.generation
    }

    /// Retrieve node metadata by ID.
    #[inline(always)]
    pub fn node(&self, node_id: u32) -> Option<&CsrNodeRecord> {
        let idx = node_id as usize;
        if idx < self.node_count() {
            unsafe { Some(&*self.nodes.add(idx)) }
        } else {
            None
        }
    }

    /// Retrieve outgoing edges from node `u`. Sub-100ns zero-allocation slice retrieval.
    #[inline(always)]
    pub fn outgoing_edges(&self, u: u32) -> &[u32] {
        let idx = u as usize;
        if idx >= self.node_count() {
            return &[];
        }
        unsafe {
            let start = *self.row_offsets.add(idx) as usize;
            let end = *self.row_offsets.add(idx + 1) as usize;
            let ptr = self.col_indices.add(start);
            std::slice::from_raw_parts(ptr, end - start)
        }
    }

    /// Retrieve edge attributes for outgoing edges of node `u`.
    #[inline(always)]
    pub fn edge_attributes(&self, u: u32) -> &[u16] {
        let idx = u as usize;
        if idx >= self.node_count() {
            return &[];
        }
        unsafe {
            let start = *self.row_offsets.add(idx) as usize;
            let end = *self.row_offsets.add(idx + 1) as usize;
            let ptr = self.attributes.add(start);
            std::slice::from_raw_parts(ptr, end - start)
        }
    }

    /// Breadth-first search traversal reaching dependent nodes up to `max_depth`.
    pub fn bfs_reachability(&self, start_node: u32, max_depth: usize) -> Vec<u32> {
        let mut visited = std::collections::HashSet::new();
        let mut queue = std::collections::VecDeque::new();

        visited.insert(start_node);
        queue.push_back((start_node, 0usize));

        let mut reachable = Vec::new();

        while let Some((curr, depth)) = queue.pop_front() {
            if depth >= max_depth {
                continue;
            }
            for &target in self.outgoing_edges(curr) {
                if visited.insert(target) {
                    reachable.push(target);
                    queue.push_back((target, depth + 1));
                }
            }
        }
        reachable
    }

    /// Whether this reader holds validated CSR v2 bidirectional edge tables and string pools.
    #[inline(always)]
    pub fn is_v2(&self) -> bool {
        self.v2.is_some()
    }

    #[inline(always)]
    pub fn format_version(&self) -> u32 {
        self.header.version
    }

    #[inline(always)]
    fn v2(&self) -> &CsrV2ReaderData {
        self.v2
            .as_ref()
            .expect("CsrGraphReader v2 accessor called on v1 reader")
    }

    #[inline(always)]
    fn v2_pool_str(&self) -> &str {
        let v2 = self.v2();
        unsafe {
            let bytes = std::slice::from_raw_parts(v2.string_pool, v2.string_pool_len);
            std::str::from_utf8_unchecked(bytes)
        }
    }

    #[inline(always)]
    fn v2_str_at(&self, offsets: *const u32, rank: u32) -> &str {
        let pool = self.v2_pool_str();
        unsafe {
            let start = *offsets.add(rank as usize) as usize;
            let end = *offsets.add(rank as usize + 1) as usize;
            pool.get_unchecked(start..end)
        }
    }

    #[inline(always)]
    pub fn v2_symbol_count(&self) -> usize {
        self.v2().header.symbol_count as usize
    }

    #[inline(always)]
    pub fn v2_file_count(&self) -> usize {
        self.v2().header.file_count as usize
    }

    #[inline(always)]
    pub fn v2_symbol_str(&self, rank: u32) -> &str {
        debug_assert!((rank as usize) < self.v2_symbol_count());
        self.v2_str_at(self.v2().symbol_str_offsets, rank)
    }

    #[inline(always)]
    pub fn v2_file_str(&self, rank: u32) -> &str {
        debug_assert!((rank as usize) < self.v2_file_count());
        self.v2_str_at(self.v2().file_str_offsets, rank)
    }

    #[inline(always)]
    pub fn v2_kind_label_str(&self, rank: u32) -> &str {
        debug_assert!((rank as usize) < self.v2().header.kind_count as usize);
        self.v2_str_at(self.v2().kind_str_offsets, rank)
    }

    #[inline(always)]
    pub fn v2_resolution_label_str(&self, rank: u32) -> &str {
        debug_assert!((rank as usize) < self.v2().header.resolution_label_count as usize);
        self.v2_str_at(self.v2().resolution_str_offsets, rank)
    }

    /// Binary search for `symbol` in the byte-sorted v2 symbol string table.
    pub fn v2_symbol_rank(&self, symbol: &str) -> Option<u32> {
        let count = self.v2_symbol_count();
        let mut lo = 0usize;
        let mut hi = count;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            match self.v2_symbol_str(mid as u32).cmp(symbol) {
                std::cmp::Ordering::Less => lo = mid + 1,
                std::cmp::Ordering::Greater => hi = mid,
                std::cmp::Ordering::Equal => return Some(mid as u32),
            }
        }
        None
    }

    #[inline(always)]
    pub fn v2_edge_source_symbol_rank(&self, id: u32) -> u32 {
        assert!((id as usize) < self.edge_count());
        unsafe { *self.v2().edge_source_symbol.add(id as usize) }
    }

    #[inline(always)]
    pub fn v2_edge_target_symbol_rank(&self, id: u32) -> u32 {
        assert!((id as usize) < self.edge_count());
        unsafe { *self.v2().edge_target_symbol.add(id as usize) }
    }

    #[inline(always)]
    pub fn v2_edge_source_file_rank(&self, id: u32) -> u32 {
        assert!((id as usize) < self.edge_count());
        unsafe { *self.v2().edge_source_file.add(id as usize) }
    }

    #[inline(always)]
    pub fn v2_edge_target_file_rank(&self, id: u32) -> u32 {
        assert!((id as usize) < self.edge_count());
        unsafe { *self.v2().edge_target_file.add(id as usize) }
    }

    #[inline(always)]
    pub fn v2_edge_kind_rank(&self, id: u32) -> u32 {
        assert!((id as usize) < self.edge_count());
        unsafe { *self.v2().edge_kind.add(id as usize) }
    }

    #[inline(always)]
    pub fn v2_edge_resolution_rank(&self, id: u32) -> u32 {
        assert!((id as usize) < self.edge_count());
        unsafe { *self.v2().edge_resolution.add(id as usize) }
    }

    #[inline(always)]
    pub fn v2_edge_confidence(&self, id: u32) -> f32 {
        assert!((id as usize) < self.edge_count());
        f32::from_bits(unsafe { *self.v2().edge_confidence_bits.add(id as usize) })
    }

    #[inline(always)]
    pub fn v2_edge_source_symbol(&self, id: u32) -> &str {
        self.v2_symbol_str(self.v2_edge_source_symbol_rank(id))
    }

    #[inline(always)]
    pub fn v2_edge_target_symbol(&self, id: u32) -> &str {
        self.v2_symbol_str(self.v2_edge_target_symbol_rank(id))
    }

    #[inline(always)]
    pub fn v2_edge_source_file(&self, id: u32) -> &str {
        self.v2_file_str(self.v2_edge_source_file_rank(id))
    }

    #[inline(always)]
    pub fn v2_edge_target_file(&self, id: u32) -> &str {
        self.v2_file_str(self.v2_edge_target_file_rank(id))
    }

    #[inline(always)]
    pub fn v2_edge_kind(&self, id: u32) -> devmap_extract::model::EdgeKind {
        self.v2().kind_values[self.v2_edge_kind_rank(id) as usize]
    }

    #[inline(always)]
    pub fn v2_edge_kind_label(&self, id: u32) -> &str {
        self.v2_kind_label_str(self.v2_edge_kind_rank(id))
    }

    #[inline(always)]
    pub fn v2_edge_resolution_label(&self, id: u32) -> Option<&str> {
        let rank = self.v2_edge_resolution_rank(id);
        if rank == CSR_V2_NO_RESOLUTION {
            None
        } else {
            Some(self.v2_resolution_label_str(rank))
        }
    }

    #[inline(always)]
    pub fn v2_has_stored_resolutions(&self) -> bool {
        (self.v2().header.v2_flags & CSR_V2_FLAG_HAS_STORED_RESOLUTIONS) != 0
    }

    #[inline(always)]
    pub fn v2_edge_resolution(&self, id: u32) -> devmap_resolve::model::Evidence {
        let v2 = self.v2();
        if (v2.header.v2_flags & CSR_V2_FLAG_HAS_STORED_RESOLUTIONS) != 0 {
            let rank = self.v2_edge_resolution_rank(id);
            if rank != CSR_V2_NO_RESOLUTION {
                return devmap_resolve::model::Evidence {
                    kind: v2.resolution_kinds[rank as usize],
                    source: devmap_resolve::model::ResolutionSource::Stored,
                };
            }
        }
        devmap_resolve::model::Evidence {
            kind: if self.v2_edge_source_file_rank(id) == self.v2_edge_target_file_rank(id) {
                devmap_resolve::model::ResolutionKind::SameFile
            } else {
                devmap_resolve::model::ResolutionKind::UniqueGlobal
            },
            source: devmap_resolve::model::ResolutionSource::Reconstructed,
        }
    }

    #[inline(always)]
    pub fn v2_confidence_mismatches(&self) -> usize {
        self.v2().header.confidence_mismatches as usize
    }

    #[inline(always)]
    pub fn v2_analysis_json_bytes(&self) -> Option<&[u8]> {
        let v2 = self.v2();
        if (v2.header.v2_flags & CSR_V2_FLAG_HAS_ANALYSIS) == 0 {
            return None;
        }
        Some(unsafe { std::slice::from_raw_parts(v2.analysis_ptr, v2.analysis_len) })
    }

    #[inline(always)]
    pub fn v2_db_paths_count(&self) -> u64 {
        self.v2.as_ref().map_or(0, |v2| v2.header.db_paths_count)
    }

    #[inline(always)]
    fn v2_adj_run(&self, offsets: *const u32, ids: *const u32, ranks: usize, rank: u32) -> &[u32] {
        let idx = rank as usize;
        if idx >= ranks {
            return &[];
        }
        unsafe {
            let start = *offsets.add(idx) as usize;
            let end = *offsets.add(idx + 1) as usize;
            std::slice::from_raw_parts(ids.add(start), end - start)
        }
    }

    #[inline(always)]
    pub fn v2_by_source_symbol_run(&self, rank: u32) -> &[u32] {
        let v2 = self.v2();
        self.v2_adj_run(
            v2.by_source_symbol_offsets,
            v2.by_source_symbol_ids,
            v2.header.symbol_count as usize,
            rank,
        )
    }

    #[inline(always)]
    pub fn v2_by_target_symbol_run(&self, rank: u32) -> &[u32] {
        let v2 = self.v2();
        self.v2_adj_run(
            v2.by_target_symbol_offsets,
            v2.by_target_symbol_ids,
            v2.header.symbol_count as usize,
            rank,
        )
    }

    #[inline(always)]
    pub fn v2_by_source_file_run(&self, rank: u32) -> &[u32] {
        let v2 = self.v2();
        self.v2_adj_run(
            v2.by_source_file_offsets,
            v2.by_source_file_ids,
            v2.header.file_count as usize,
            rank,
        )
    }

    #[inline(always)]
    pub fn v2_by_target_file_run(&self, rank: u32) -> &[u32] {
        let v2 = self.v2();
        self.v2_adj_run(
            v2.by_target_file_offsets,
            v2.by_target_file_ids,
            v2.header.file_count as usize,
            rank,
        )
    }
}

/// Optional CSR v2 payload attached to [`CsrGraphWriter`] to emit a full
/// bidirectional zero-copy graph sidecar.
pub struct CsrV2Payload {
    pub has_stored_resolutions: bool,
    pub confidence_mismatches: u64,
    pub string_pool: Vec<u8>,
    pub symbol_str_offsets: Vec<u32>,
    pub file_str_offsets: Vec<u32>,
    pub kind_str_offsets: Vec<u32>,
    pub resolution_str_offsets: Vec<u32>,
    pub edge_source_symbol: Vec<u32>,
    pub edge_target_symbol: Vec<u32>,
    pub edge_source_file: Vec<u32>,
    pub edge_target_file: Vec<u32>,
    pub edge_kind: Vec<u32>,
    pub edge_resolution: Vec<u32>,
    pub edge_confidence_bits: Vec<u32>,
    pub by_source_symbol_offsets: Vec<u32>,
    pub by_source_symbol_ids: Vec<u32>,
    pub by_target_symbol_offsets: Vec<u32>,
    pub by_target_symbol_ids: Vec<u32>,
    pub by_source_file_offsets: Vec<u32>,
    pub by_source_file_ids: Vec<u32>,
    pub by_target_file_offsets: Vec<u32>,
    pub by_target_file_ids: Vec<u32>,
    pub analysis_json: Option<Vec<u8>>,
    pub db_paths_count: u64,
}

/// Builder for constructing flat CSR binary representations.
pub struct CsrGraphWriter {
    generation: u64,
    nodes: Vec<CsrNodeRecord>,
    edges: Vec<Vec<(u32, u16)>>, // node_id -> Vec<(target_id, attribute)>
    v2: Option<CsrV2Payload>,
}

impl CsrGraphWriter {
    pub fn new(generation: u64) -> Self {
        Self {
            generation,
            nodes: Vec::new(),
            edges: Vec::new(),
            v2: None,
        }
    }

    pub fn with_v2_payload(mut self, payload: CsrV2Payload) -> Self {
        self.v2 = Some(payload);
        self
    }

    pub fn add_node(&mut self, mut record: CsrNodeRecord) -> u32 {
        let id = self.nodes.len() as u32;
        record.node_id = id;
        self.nodes.push(record);
        self.edges.push(Vec::new());
        id
    }

    pub fn add_edge(&mut self, source: u32, target: u32, attribute: u16) {
        let s_idx = source as usize;
        if s_idx >= self.edges.len() {
            self.edges.resize(s_idx + 1, Vec::new());
            while self.nodes.len() <= s_idx {
                self.nodes.push(CsrNodeRecord {
                    node_id: self.nodes.len() as u32,
                    ..Default::default()
                });
            }
        }
        self.edges[s_idx].push((target, attribute));
    }

    /// Serialize into contiguous byte buffer adhering to alignment requirements.
    pub fn build(mut self) -> Vec<u8> {
        let n = self.nodes.len();
        let mut edge_count = 0usize;
        for (i, edge_list) in self.edges.iter_mut().enumerate() {
            edge_list.sort_by_key(|(t, _)| *t);
            self.nodes[i].out_degree = edge_list.len() as u32;
            edge_count += edge_list.len();
        }

        let header_size = if self.v2.is_some() {
            align_8(std::mem::size_of::<CsrHeader>() + std::mem::size_of::<CsrV2Header>())
        } else {
            128usize // padded v1 header
        };
        let nodes_offset = header_size;
        let nodes_size = n * std::mem::size_of::<CsrNodeRecord>();

        let row_offsets_offset = align_8(nodes_offset + nodes_size);
        let row_offsets_size = (n + 1) * std::mem::size_of::<u64>();

        let col_indices_offset = align_8(row_offsets_offset + row_offsets_size);
        let col_indices_size = edge_count * std::mem::size_of::<u32>();

        let attributes_offset = align_8(col_indices_offset + col_indices_size);
        let attributes_size = edge_count * std::mem::size_of::<u16>();

        let v1_end = align_8(attributes_offset + attributes_size);

        // Compute v2 section layout if present.
        let v2_layout = self.v2.as_ref().map(|p| {
            let mut cursor = v1_end;
            let mut alloc = |bytes: usize| -> usize {
                let off = align_8(cursor);
                cursor = off + bytes;
                off
            };
            let string_pool_offset = alloc(p.string_pool.len());
            let symbol_str_offsets_offset = alloc(p.symbol_str_offsets.len() * 4);
            let file_str_offsets_offset = alloc(p.file_str_offsets.len() * 4);
            let kind_str_offsets_offset = alloc(p.kind_str_offsets.len() * 4);
            let resolution_str_offsets_offset = alloc(p.resolution_str_offsets.len() * 4);

            let edge_source_symbol_offset = alloc(p.edge_source_symbol.len() * 4);
            let edge_target_symbol_offset = alloc(p.edge_target_symbol.len() * 4);
            let edge_source_file_offset = alloc(p.edge_source_file.len() * 4);
            let edge_target_file_offset = alloc(p.edge_target_file.len() * 4);
            let edge_kind_offset = alloc(p.edge_kind.len() * 4);
            let edge_resolution_offset = alloc(p.edge_resolution.len() * 4);
            let edge_confidence_bits_offset = alloc(p.edge_confidence_bits.len() * 4);

            let by_source_symbol_offsets_offset = alloc(p.by_source_symbol_offsets.len() * 4);
            let by_source_symbol_ids_offset = alloc(p.by_source_symbol_ids.len() * 4);
            let by_target_symbol_offsets_offset = alloc(p.by_target_symbol_offsets.len() * 4);
            let by_target_symbol_ids_offset = alloc(p.by_target_symbol_ids.len() * 4);
            let by_source_file_offsets_offset = alloc(p.by_source_file_offsets.len() * 4);
            let by_source_file_ids_offset = alloc(p.by_source_file_ids.len() * 4);
            let by_target_file_offsets_offset = alloc(p.by_target_file_offsets.len() * 4);
            let by_target_file_ids_offset = alloc(p.by_target_file_ids.len() * 4);

            let analysis_len = p.analysis_json.as_ref().map_or(0, Vec::len);
            let analysis_offset = alloc(analysis_len);

            let mut v2_flags = 0u32;
            if p.has_stored_resolutions {
                v2_flags |= CSR_V2_FLAG_HAS_STORED_RESOLUTIONS;
            }
            if p.analysis_json.is_some() {
                v2_flags |= CSR_V2_FLAG_HAS_ANALYSIS;
            }
            let header = CsrV2Header {
                v2_magic: *DC_V2_MAGIC,
                v2_flags,
                symbol_count: p.symbol_str_offsets.len().saturating_sub(1) as u32,
                file_count: p.file_str_offsets.len().saturating_sub(1) as u32,
                kind_count: p.kind_str_offsets.len().saturating_sub(1) as u32,
                resolution_label_count: p.resolution_str_offsets.len().saturating_sub(1) as u32,
                _reserved: 0,
                confidence_mismatches: p.confidence_mismatches,
                string_pool_offset: string_pool_offset as u64,
                string_pool_len: p.string_pool.len() as u64,
                symbol_str_offsets_offset: symbol_str_offsets_offset as u64,
                file_str_offsets_offset: file_str_offsets_offset as u64,
                kind_str_offsets_offset: kind_str_offsets_offset as u64,
                resolution_str_offsets_offset: resolution_str_offsets_offset as u64,
                edge_source_symbol_offset: edge_source_symbol_offset as u64,
                edge_target_symbol_offset: edge_target_symbol_offset as u64,
                edge_source_file_offset: edge_source_file_offset as u64,
                edge_target_file_offset: edge_target_file_offset as u64,
                edge_kind_offset: edge_kind_offset as u64,
                edge_resolution_offset: edge_resolution_offset as u64,
                edge_confidence_bits_offset: edge_confidence_bits_offset as u64,
                by_source_symbol_offsets_offset: by_source_symbol_offsets_offset as u64,
                by_source_symbol_ids_offset: by_source_symbol_ids_offset as u64,
                by_target_symbol_offsets_offset: by_target_symbol_offsets_offset as u64,
                by_target_symbol_ids_offset: by_target_symbol_ids_offset as u64,
                by_source_file_offsets_offset: by_source_file_offsets_offset as u64,
                by_source_file_ids_offset: by_source_file_ids_offset as u64,
                by_target_file_offsets_offset: by_target_file_offsets_offset as u64,
                by_target_file_ids_offset: by_target_file_ids_offset as u64,
                analysis_offset: analysis_offset as u64,
                analysis_len: analysis_len as u64,
                db_paths_count: p.db_paths_count,
            };
            (header, align_8(cursor))
        });

        let total_size = v2_layout.map_or(v1_end, |(_, end)| end);
        let mut buffer = vec![0u8; total_size];

        let header = CsrHeader {
            magic: *DC_GRAPH_MAGIC,
            version: if self.v2.is_some() {
                DC_GRAPH_VERSION_V2
            } else {
                DC_GRAPH_VERSION
            },
            flags: 0,
            generation: self.generation,
            node_count: n as u64,
            edge_count: edge_count as u64,
            nodes_offset: nodes_offset as u64,
            row_offsets_offset: row_offsets_offset as u64,
            col_indices_offset: col_indices_offset as u64,
            attributes_offset: attributes_offset as u64,
        };

        // The buffer is a `Vec<u8>`, aligned to 1: write through byte pointers so
        // no typed store assumes more.
        unsafe {
            std::ptr::write_unaligned(buffer.as_mut_ptr() as *mut CsrHeader, header);
        }

        // Copy nodes
        if n > 0 {
            unsafe {
                std::ptr::copy_nonoverlapping(
                    self.nodes.as_ptr() as *const u8,
                    buffer.as_mut_ptr().add(nodes_offset),
                    nodes_size,
                );
            }
        }

        // Build row offsets, col indices, attributes
        let mut current_offset = 0u64;
        let mut row_offsets = Vec::with_capacity(n + 1);
        let mut col_indices = Vec::with_capacity(edge_count);
        let mut attributes = Vec::with_capacity(edge_count);

        for edge_list in &self.edges {
            row_offsets.push(current_offset);
            for &(target, attr) in edge_list {
                col_indices.push(target);
                attributes.push(attr);
            }
            current_offset += edge_list.len() as u64;
        }
        row_offsets.push(current_offset);

        unsafe {
            std::ptr::copy_nonoverlapping(
                row_offsets.as_ptr() as *const u8,
                buffer.as_mut_ptr().add(row_offsets_offset),
                row_offsets_size,
            );

            if edge_count > 0 {
                std::ptr::copy_nonoverlapping(
                    col_indices.as_ptr() as *const u8,
                    buffer.as_mut_ptr().add(col_indices_offset),
                    col_indices_size,
                );
                std::ptr::copy_nonoverlapping(
                    attributes.as_ptr() as *const u8,
                    buffer.as_mut_ptr().add(attributes_offset),
                    attributes_size,
                );
            }
        }

        if let (Some(p), Some((v2_header, _))) = (self.v2.as_ref(), v2_layout) {
            unsafe {
                std::ptr::write_unaligned(
                    buffer.as_mut_ptr().add(std::mem::size_of::<CsrHeader>()) as *mut CsrV2Header,
                    v2_header,
                );
            }
            let copy_bytes = |buf: &mut [u8], off: u64, src: &[u8]| {
                if !src.is_empty() {
                    let start = off as usize;
                    buf[start..start + src.len()].copy_from_slice(src);
                }
            };
            let copy_u32s = |buf: &mut [u8], off: u64, src: &[u32]| {
                if !src.is_empty() {
                    let byte_len = std::mem::size_of_val(src);
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            src.as_ptr() as *const u8,
                            buf.as_mut_ptr().add(off as usize),
                            byte_len,
                        );
                    }
                }
            };
            copy_bytes(&mut buffer, v2_header.string_pool_offset, &p.string_pool);
            copy_u32s(
                &mut buffer,
                v2_header.symbol_str_offsets_offset,
                &p.symbol_str_offsets,
            );
            copy_u32s(
                &mut buffer,
                v2_header.file_str_offsets_offset,
                &p.file_str_offsets,
            );
            copy_u32s(
                &mut buffer,
                v2_header.kind_str_offsets_offset,
                &p.kind_str_offsets,
            );
            copy_u32s(
                &mut buffer,
                v2_header.resolution_str_offsets_offset,
                &p.resolution_str_offsets,
            );
            copy_u32s(
                &mut buffer,
                v2_header.edge_source_symbol_offset,
                &p.edge_source_symbol,
            );
            copy_u32s(
                &mut buffer,
                v2_header.edge_target_symbol_offset,
                &p.edge_target_symbol,
            );
            copy_u32s(
                &mut buffer,
                v2_header.edge_source_file_offset,
                &p.edge_source_file,
            );
            copy_u32s(
                &mut buffer,
                v2_header.edge_target_file_offset,
                &p.edge_target_file,
            );
            copy_u32s(&mut buffer, v2_header.edge_kind_offset, &p.edge_kind);
            copy_u32s(
                &mut buffer,
                v2_header.edge_resolution_offset,
                &p.edge_resolution,
            );
            copy_u32s(
                &mut buffer,
                v2_header.edge_confidence_bits_offset,
                &p.edge_confidence_bits,
            );
            copy_u32s(
                &mut buffer,
                v2_header.by_source_symbol_offsets_offset,
                &p.by_source_symbol_offsets,
            );
            copy_u32s(
                &mut buffer,
                v2_header.by_source_symbol_ids_offset,
                &p.by_source_symbol_ids,
            );
            copy_u32s(
                &mut buffer,
                v2_header.by_target_symbol_offsets_offset,
                &p.by_target_symbol_offsets,
            );
            copy_u32s(
                &mut buffer,
                v2_header.by_target_symbol_ids_offset,
                &p.by_target_symbol_ids,
            );
            copy_u32s(
                &mut buffer,
                v2_header.by_source_file_offsets_offset,
                &p.by_source_file_offsets,
            );
            copy_u32s(
                &mut buffer,
                v2_header.by_source_file_ids_offset,
                &p.by_source_file_ids,
            );
            copy_u32s(
                &mut buffer,
                v2_header.by_target_file_offsets_offset,
                &p.by_target_file_offsets,
            );
            copy_u32s(
                &mut buffer,
                v2_header.by_target_file_ids_offset,
                &p.by_target_file_ids,
            );
            if let Some(analysis) = p.analysis_json.as_deref() {
                copy_bytes(&mut buffer, v2_header.analysis_offset, analysis);
            }
        }

        buffer
    }

    pub fn write_to_file(self, path: &Path) -> Result<()> {
        let bytes = self.build();
        let parent = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(parent)?;
        // Written beside the target and renamed over it, never in place: a
        // reader that has `path` mapped keeps the old, complete inode, where
        // `File::create` on the same file would truncate the pages under it
        // (SIGBUS on its next touch) or rewrite them under its checked bounds.
        static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let name = path
            .file_name()
            .context("CSR graph path has no file name")?
            .to_string_lossy();
        let temp = parent.join(format!(
            ".{name}.tmp-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let written = (|| -> Result<()> {
            let mut file = File::create(&temp)?;
            file.write_all(&bytes)?;
            file.sync_all()?;
            // A replaced file keeps its permissions: the rename would
            // otherwise swap in the temp file's default mode.
            if let Ok(existing) = std::fs::metadata(path) {
                std::fs::set_permissions(&temp, existing.permissions())?;
            }
            std::fs::rename(&temp, path).map_err(|source| {
                anyhow::Error::new(CsrPlaceFailed {
                    path: path.to_path_buf(),
                    source,
                })
            })?;
            Ok(())
        })();
        if written.is_err() {
            let _ = std::fs::remove_file(&temp);
            return written;
        }
        // The file is in place. Make the rename itself durable. Not all
        // platforms can open a directory for syncing (Windows cannot), and the
        // data file is already synced, so only a Unix failure is reported, and
        // as what it is: written, with its durability unconfirmed.
        #[cfg(unix)]
        {
            if let Err(source) = File::open(parent).and_then(|dir| dir.sync_all()) {
                return Err(anyhow::Error::new(CsrWrittenUnsynced {
                    path: path.to_path_buf(),
                    source,
                }));
            }
        }
        Ok(())
    }
}

/// The temp file was written but could not be renamed over the target (a
/// directory is there, or the target's directory refused it). Nothing was
/// placed, and the temp file is removed.
#[derive(Debug)]
pub(crate) struct CsrPlaceFailed {
    pub(crate) path: std::path::PathBuf,
    pub(crate) source: std::io::Error,
}

impl std::fmt::Display for CsrPlaceFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "cannot place CSR file {}: {}",
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for CsrPlaceFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

/// A `.csr` file was written and renamed into place, but syncing its directory
/// failed, so the rename may not survive a crash. The file is there and valid;
/// a caller must not report it as not written.
#[derive(Debug)]
pub(crate) struct CsrWrittenUnsynced {
    pub(crate) path: std::path::PathBuf,
    pub(crate) source: std::io::Error,
}

impl std::fmt::Display for CsrWrittenUnsynced {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "CSR file {} was written, but syncing its directory failed ({}), so it may not \
             survive a crash",
            self.path.display(),
            self.source
        )
    }
}

impl std::error::Error for CsrWrittenUnsynced {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.source)
    }
}

fn align_8(n: usize) -> usize {
    (n + 7) & !7
}
