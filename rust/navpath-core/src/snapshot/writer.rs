use std::{fs::File, io::{BufWriter, Write}, path::Path};

#[cfg(not(target_endian = "little"))]
use byteorder::{ByteOrder, LittleEndian};

use rayon::prelude::*;

use super::manifest::{align_up, Manifest, SnapshotCounts, ALT_FORMAT_BLOCKS, ALT_FORMAT_PACKED, ALT_FORMAT_U16, ALT_QUANTUM_MS, ALT_SECTION_ALIGN, MANIFEST_OFFSET_COUNT, SNAPSHOT_VERSION};

#[derive(Debug, thiserror::Error)]
pub enum WriterError {
    #[error(transparent)]
    Io(#[from] std::io::Error),
    #[error("length mismatch: {0}")]
    LengthMismatch(&'static str),
}

#[derive(Debug, Clone, Copy)]
pub struct WriteResult {
    pub manifest: Manifest,
    pub hash: [u8; 32],
}

/// Streams every written byte into the blake3 hasher as well as the file, so the
/// snapshot is hashed incrementally instead of buffering the whole image in RAM.
struct HashingWriter<W: Write> {
    inner: W,
    hasher: blake3::Hasher,
    written: u64,
}

impl<W: Write> HashingWriter<W> {
    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), WriterError> {
        // Above this size hashing on several threads beats one.
        if bytes.len() >= 1 << 20 {
            self.hasher.update_rayon(bytes);
        } else {
            self.hasher.update(bytes);
        }
        self.inner.write_all(bytes)?;
        self.written += bytes.len() as u64;
        Ok(())
    }

    /// Zero-pad up to the given absolute offset (section alignment).
    fn pad_to(&mut self, off: u64) -> Result<(), WriterError> {
        debug_assert!(off >= self.written);
        const ZEROS: [u8; 4096] = [0u8; 4096];
        let mut remaining = off - self.written;
        while remaining > 0 {
            let n = remaining.min(ZEROS.len() as u64) as usize;
            self.write_bytes(&ZEROS[..n])?;
            remaining -= n as u64;
        }
        Ok(())
    }

    /// Write a 4-byte-element slice as little-endian bytes. On little-endian targets this
    /// is a single zero-copy pass; elsewhere it converts through a scratch buffer.
    fn write_u32s(&mut self, vals: &[u32]) -> Result<(), WriterError> {
        #[cfg(target_endian = "little")]
        {
            let bytes = unsafe {
                std::slice::from_raw_parts(vals.as_ptr() as *const u8, vals.len() * 4)
            };
            self.write_bytes(bytes)
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut scratch = vec![0u8; 64 * 1024];
            for chunk in vals.chunks(scratch.len() / 4) {
                let buf = &mut scratch[..chunk.len() * 4];
                LittleEndian::write_u32_into(chunk, buf);
                self.write_bytes(buf)?;
            }
            Ok(())
        }
    }

    fn write_f32s(&mut self, vals: &[f32]) -> Result<(), WriterError> {
        #[cfg(target_endian = "little")]
        {
            let bytes = unsafe {
                std::slice::from_raw_parts(vals.as_ptr() as *const u8, vals.len() * 4)
            };
            self.write_bytes(bytes)
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut scratch = vec![0u8; 64 * 1024];
            for chunk in vals.chunks(scratch.len() / 4) {
                let buf = &mut scratch[..chunk.len() * 4];
                LittleEndian::write_f32_into(chunk, buf);
                self.write_bytes(buf)?;
            }
            Ok(())
        }
    }

    fn write_u16s(&mut self, vals: &[u16]) -> Result<(), WriterError> {
        #[cfg(target_endian = "little")]
        {
            let bytes = unsafe {
                std::slice::from_raw_parts(vals.as_ptr() as *const u8, vals.len() * 2)
            };
            self.write_bytes(bytes)
        }
        #[cfg(not(target_endian = "little"))]
        {
            let mut scratch = vec![0u8; 64 * 1024];
            for chunk in vals.chunks(scratch.len() / 2) {
                let buf = &mut scratch[..chunk.len() * 2];
                LittleEndian::write_u16_into(chunk, buf);
                self.write_bytes(buf)?;
            }
            Ok(())
        }
    }
}

/// ALT section encoding to write (see [`super::alt_pack`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum AltFormat {
    /// Plain interleaved u16 quanta.
    #[default]
    U16,
    /// Clustered u8 offsets from per-cluster u16 bases.
    Packed,
    /// Exact 4x4-tile blocks (see [`super::alt_blocks`]).
    Blocks,
}

/// Writer options beyond the section data.
#[derive(Debug, Clone, Copy, Default)]
pub struct WriteOptions {
    pub alt_format: AltFormat,
}

/// All inputs for a snapshot (current version: [`SNAPSHOT_VERSION`]). Coordinates are
/// pre-packed (see `pack_coord`) and MUST be strictly ascending (node ids are assigned
/// in key order); the walk graph is CSR with a per-slot diagonal bitmap; `lm_tab` is
/// the interleaved quantized ALT table `[node][landmark][fw,bw]` (u16 quanta, 0xFFFF =
/// unreachable) — the writer encodes it per [`WriteOptions::alt_format`].
pub struct SnapshotSections<'a> {
    pub coords_packed: &'a [u32],
    pub walk_offsets: &'a [u32],
    pub walk_dst: &'a [u32],
    pub walk_diag: &'a [u8],
    pub comp: &'a [u16],
    pub walk_components: u32,
    pub macro_src: &'a [u32],
    pub macro_dst: &'a [u32],
    pub macro_w: &'a [f32],
    pub macro_kind_first: &'a [u32],
    pub macro_id_first: &'a [u32],
    pub macro_meta_offs: &'a [u32],
    pub macro_meta_lens: &'a [u32],
    pub macro_meta_blob: &'a [u8],
    pub req_tags: &'a [u32],
    pub landmarks: &'a [u32],
    pub lm_tab: &'a [u16],
    pub fairy_nodes: &'a [u32],
    pub fairy_cost_ms: &'a [f32],
    pub fairy_meta_offs: &'a [u32],
    pub fairy_meta_lens: &'a [u32],
    pub fairy_meta_blob: &'a [u8],
}

/// Write a snapshot with the plain u16 ALT table (the historical entry point; the file
/// is written in the CURRENT format version).
pub fn write_snapshot_v8(path: impl AsRef<Path>, s: &SnapshotSections) -> Result<WriteResult, WriterError> {
    write_snapshot(path, s, &WriteOptions::default())
}

/// Section placement of an image: the finished manifest and the file length.
struct Layout {
    manifest: Manifest,
    offs: [u64; MANIFEST_OFFSET_COUNT],
    file_len: u64,
    alt: AltSection,
}

/// The ALT section as it will be written.
pub(super) enum AltSection {
    /// `SnapshotSections::lm_tab` itself.
    Plain,
    /// Cluster records, then the exception list.
    Packed(Vec<u8>, Vec<u8>),
    Blocks(Vec<u8>),
}

impl AltSection {
    pub(super) fn encode(tab: &[u16], keys: &[u32], landmarks: usize, format: AltFormat) -> Result<Self, WriterError> {
        if tab.len() != keys.len() * landmarks * 2 {
            return Err(WriterError::LengthMismatch("lm_tab"));
        }
        Ok(match format {
            AltFormat::U16 => AltSection::Plain,
            AltFormat::Packed => {
                let (records, exceptions) = super::alt_pack::pack_alt_parts(tab, keys.len(), landmarks);
                AltSection::Packed(records, exceptions)
            }
            AltFormat::Blocks => AltSection::Blocks(super::alt_blocks::pack_blocks(tab, keys, landmarks)),
        })
    }
}

/// `alt` replaces `s.lm_tab` unless it is [`AltSection::Plain`].
fn layout(s: &SnapshotSections, alt: AltSection) -> Result<Layout, WriterError> {
    let n = s.coords_packed.len();
    let e = s.walk_dst.len();
    let m = s.macro_src.len();
    let fr = s.fairy_nodes.len();
    let lm = s.landmarks.len();

    if s.walk_offsets.len() != n + 1 {
        return Err(WriterError::LengthMismatch("walk_offsets"));
    }
    if s.walk_diag.len() != e.div_ceil(8) {
        return Err(WriterError::LengthMismatch("walk_diag"));
    }
    if s.comp.len() != n {
        return Err(WriterError::LengthMismatch("comp"));
    }
    if s.macro_dst.len() != m || s.macro_w.len() != m || s.macro_kind_first.len() != m
        || s.macro_id_first.len() != m || s.macro_meta_offs.len() != m || s.macro_meta_lens.len() != m
    {
        return Err(WriterError::LengthMismatch("macro arrays"));
    }
    if s.coords_packed.windows(2).any(|w| w[0] >= w[1]) {
        return Err(WriterError::LengthMismatch("coords_packed must be strictly ascending"));
    }
    let (alt_format, alt_exceptions, lm_bytes) = match &alt {
        AltSection::Plain => (ALT_FORMAT_U16, 0, n * lm * 4),
        AltSection::Packed(r, e) => (ALT_FORMAT_PACKED, e.len() / super::alt_pack::EXCEPTION_BYTES, r.len() + e.len()),
        AltSection::Blocks(b) => {
            let records = b.len() - super::alt_blocks::directory_bytes(n, lm);
            (ALT_FORMAT_BLOCKS, records / super::alt_blocks::UNIT, b.len())
        }
    };
    if s.fairy_cost_ms.len() != fr || s.fairy_meta_offs.len() != fr || s.fairy_meta_lens.len() != fr {
        return Err(WriterError::LengthMismatch("fairy arrays"));
    }

    let counts = SnapshotCounts {
        nodes: n as u32,
        walk_edges: e as u32,
        macro_edges: m as u32,
        req_tags: s.req_tags.len() as u32,
        landmarks: lm as u32,
        fairy_rings: fr as u32,
        walk_components: s.walk_components,
    };

    // Lay out sections with aligned starts.
    let sizes: [u64; MANIFEST_OFFSET_COUNT] = [
        (n * 4) as u64,               // coords
        ((n + 1) * 4) as u64,         // walk_offsets
        (e * 4) as u64,               // walk_dst
        e.div_ceil(8) as u64,         // walk_diag
        (n * 2) as u64,               // comp
        (m * 4) as u64,               // macro_src
        (m * 4) as u64,               // macro_dst
        (m * 4) as u64,               // macro_w
        (m * 4) as u64,               // macro_kind_first
        (m * 4) as u64,               // macro_id_first
        (m * 4) as u64,               // macro_meta_offs
        (m * 4) as u64,               // macro_meta_lens
        s.macro_meta_blob.len() as u64,
        (s.req_tags.len() * 4) as u64,
        (lm * 4) as u64,              // landmarks
        lm_bytes as u64,              // lm_tab
        (fr * 4) as u64,              // fairy_nodes
        (fr * 4) as u64,              // fairy_cost_ms
        (fr * 4) as u64,              // fairy_meta_offs
        (fr * 4) as u64,              // fairy_meta_lens
        s.fairy_meta_blob.len() as u64,
    ];
    let mut offs = [0u64; MANIFEST_OFFSET_COUNT];
    let mut cur = Manifest::SIZE as u64;
    for i in 0..MANIFEST_OFFSET_COUNT {
        cur = align_up(cur);
        // The ALT table (index 15) starts on a huge-page boundary and the next section
        // starts on the following one, so every table page can be PMD-mapped (a
        // misaligned start forces the first and last 2 MiB of the range onto 4 KiB
        // pages). At most ~4 MiB of padding.
        if i == 15 || i == 16 {
            cur = (cur + ALT_SECTION_ALIGN - 1) & !(ALT_SECTION_ALIGN - 1);
        }
        offs[i] = cur;
        cur += sizes[i];
    }

    let manifest = Manifest {
        version: SNAPSHOT_VERSION,
        counts,
        alt_quantum_ms: ALT_QUANTUM_MS,
        alt_format,
        alt_exceptions: alt_exceptions as u32,
        off_coords: offs[0],
        off_walk_offsets: offs[1],
        off_walk_dst: offs[2],
        off_walk_diag: offs[3],
        off_comp: offs[4],
        off_macro_src: offs[5],
        off_macro_dst: offs[6],
        off_macro_w: offs[7],
        off_macro_kind_first: offs[8],
        off_macro_id_first: offs[9],
        off_macro_meta_offs: offs[10],
        off_macro_meta_lens: offs[11],
        off_macro_meta_blob: offs[12],
        off_req_tags: offs[13],
        off_landmarks: offs[14],
        off_lm_tab: offs[15],
        off_fairy_nodes: offs[16],
        off_fairy_cost_ms: offs[17],
        off_fairy_meta_offs: offs[18],
        off_fairy_meta_lens: offs[19],
        off_fairy_meta_blob: offs[20],
    };
    Ok(Layout { manifest, offs, file_len: cur + 32, alt })
}

pub fn write_snapshot(path: impl AsRef<Path>, s: &SnapshotSections, opts: &WriteOptions) -> Result<WriteResult, WriterError> {
    let l = layout(s, AltSection::encode(s.lm_tab, s.coords_packed, s.landmarks.len(), opts.alt_format)?)?;
    replace_file(path.as_ref(), |file| {
        let mut out = BufWriter::with_capacity(4 * 1024 * 1024, file);
        let hash = write_image(&mut out, s, &l)?;
        out.flush()?;
        Ok(WriteResult { manifest: l.manifest, hash })
    })
}

/// The image [`write_snapshot`] would write, in anonymous memory (huge pages requested).
pub(super) fn snapshot_image(s: &SnapshotSections, alt: AltSection) -> Result<(memmap2::Mmap, [u8; 32]), WriterError> {
    let l = layout(s, alt)?;
    let mut map = memmap2::MmapMut::map_anon(l.file_len as usize)?;
    #[cfg(target_os = "linux")]
    let _ = map.advise(memmap2::Advice::HugePage);
    // Fault the pages in from several threads: zeroing (and finding) huge pages from the
    // one writing thread took longer than everything else here together.
    map.par_chunks_mut(2 << 20).for_each(|chunk| chunk.iter_mut().step_by(4096).for_each(|b| *b = 0));
    let hash = write_image(&mut &mut map[..], s, &l)?;
    Ok((map.make_read_only()?, hash))
}

/// Write to a temp file and rename into place: overwriting the target in place would
/// truncate an inode that a running service (or bench) still has mmap'd, turning its
/// next page access into SIGBUS. Rename keeps the old inode alive until unmapped.
pub(super) fn replace_file<T>(path: &Path, write: impl FnOnce(&mut File) -> Result<T, WriterError>) -> Result<T, WriterError> {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    let tmp_path = std::path::PathBuf::from(os);
    let mut file = File::create(&tmp_path)?;
    let out = write(&mut file)?;
    // Durable before it becomes visible: a crash after the rename must not leave a
    // zero-filled or truncated snapshot under the served name.
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp_path, path)?;
    Ok(out)
}

fn write_image<W: Write>(out: W, s: &SnapshotSections, l: &Layout) -> Result<[u8; 32], WriterError> {
    let offs = &l.offs;
    let header = l.manifest.write_header();
    let mut w = HashingWriter { inner: out, hasher: blake3::Hasher::new(), written: 0 };
    w.write_bytes(&header)?;

    w.pad_to(offs[0])?;
    w.write_u32s(s.coords_packed)?;
    w.pad_to(offs[1])?;
    w.write_u32s(s.walk_offsets)?;
    w.pad_to(offs[2])?;
    w.write_u32s(s.walk_dst)?;
    w.pad_to(offs[3])?;
    w.write_bytes(s.walk_diag)?;
    w.pad_to(offs[4])?;
    w.write_u16s(s.comp)?;
    w.pad_to(offs[5])?;
    w.write_u32s(s.macro_src)?;
    w.pad_to(offs[6])?;
    w.write_u32s(s.macro_dst)?;
    w.pad_to(offs[7])?;
    w.write_f32s(s.macro_w)?;
    w.pad_to(offs[8])?;
    w.write_u32s(s.macro_kind_first)?;
    w.pad_to(offs[9])?;
    w.write_u32s(s.macro_id_first)?;
    w.pad_to(offs[10])?;
    w.write_u32s(s.macro_meta_offs)?;
    w.pad_to(offs[11])?;
    w.write_u32s(s.macro_meta_lens)?;
    w.pad_to(offs[12])?;
    w.write_bytes(s.macro_meta_blob)?;
    w.pad_to(offs[13])?;
    w.write_u32s(s.req_tags)?;
    w.pad_to(offs[14])?;
    w.write_u32s(s.landmarks)?;
    w.pad_to(offs[15])?;
    match &l.alt {
        AltSection::Plain => w.write_u16s(s.lm_tab)?,
        AltSection::Packed(records, exceptions) => {
            w.write_bytes(records)?;
            w.write_bytes(exceptions)?;
        }
        AltSection::Blocks(section) => w.write_bytes(section)?,
    }
    w.pad_to(offs[16])?;
    w.write_u32s(s.fairy_nodes)?;
    w.pad_to(offs[17])?;
    w.write_f32s(s.fairy_cost_ms)?;
    w.pad_to(offs[18])?;
    w.write_u32s(s.fairy_meta_offs)?;
    w.pad_to(offs[19])?;
    w.write_u32s(s.fairy_meta_lens)?;
    w.pad_to(offs[20])?;
    w.write_bytes(s.fairy_meta_blob)?;

    let hash: [u8; 32] = *w.hasher.finalize().as_bytes();
    w.inner.write_all(&hash)?;
    Ok(hash)
}
