use crate::document::ObjRef;
use crate::error::{OQLError, OQLResult};
use crate::schema::Schema;
use crate::simulation::filesystem::{FileHandle, FileSystem};
use crate::storage::{ScalarIndexDefinition, VectorIndexDefinition};
use crate::storage_engine::btree::OrderedIndexBase;
use crate::storage_engine::{
    BodyReader, CompiledSchema, SegmentBlocks, TypedSegment, TypedSegmentDescriptor,
    TypedSegmentIdentity,
};
use serde::{Deserialize, Serialize};
use std::cmp::Reverse;
use std::collections::{BTreeMap, BinaryHeap, HashMap, HashSet, VecDeque};
use std::ffi::OsString;
use std::io::SeekFrom;
use std::ops::{Bound, Range};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

const SEGMENT_MAGIC: [u8; 4] = *b"OWLS";
const SEGMENT_VERSION_V3: u16 = 3;
const SEGMENT_VERSION_V4: u16 = 4;
const SEGMENT_VERSION_V5: u16 = 5;
const SEGMENT_VERSION: u16 = 6;
const SEGMENT_HEADER_LEN_V2: usize = 64;
const SEGMENT_HEADER_LEN_V4: usize = 72;
const SEGMENT_HEADER_LEN: usize = 80;
const DIRECTORY_ENTRY_LEN: usize = 32;
const INDEX_BLOCK_HEADER_LEN: usize = 32;
const INDEX_PAGE_TARGET_BYTES: usize = 16 * 1024;
const INDEX_PAGE_FORMAT: u8 = 0x80;
const INDEX_PAGE_ROUTING: u8 = 0x40;
const INDEX_PAGE_FIRST: u8 = 0x01;
const INDEX_PAGE_LAST: u8 = 0x02;
const INDEX_ROUTING_HEADER_LEN: usize = 16;
const LOCATOR_MAGIC: [u8; 4] = *b"OWLL";
const LOCATOR_VERSION_V1: u16 = 1;
const LOCATOR_VERSION_V2: u16 = 2;
const LOCATOR_VERSION_V3: u16 = 3;
const LOCATOR_VERSION: u16 = 4;
const LOCATOR_HEADER_LEN_LEGACY: usize = 32;
const LOCATOR_HEADER_LEN: usize = 40;
const LOCATOR_DIRECTORY_LEN: usize = 16;
const LOCATOR_DIRECTORY_LEN_V4: usize = 24;
const LOCATOR_PAGE_HEADER_LEN: usize = 8;
const LOCATOR_PAGE_SLOTS: usize = 4_096;
const LOCATOR_PAGE_CACHE_CAPACITY: usize = 64;
#[cfg(not(test))]
const LOCATOR_SORT_CHUNK_ENTRIES: usize = 1_048_576;
#[cfg(test)]
const LOCATOR_SORT_CHUNK_ENTRIES: usize = 128;
const LOCATOR_SORT_MERGE_FAN_IN: usize = 32;
const LOCATOR_RUN_ENTRY_LEN: usize = 10;
const LOCATOR_RUN_WRITE_BUFFER: usize = 256 * 1024;
const LOCATOR_BUILD_JOURNAL_MAGIC: [u8; 4] = *b"OWLJ";
const LOCATOR_BUILD_JOURNAL_VERSION: u16 = 1;
const LOCATOR_BUILD_JOURNAL_LEN: usize = 32;
const MAX_LOCATOR_BUILD_RUNS: usize = 10_000_000;

const MANIFEST_MAGIC: [u8; 4] = *b"OWLM";
const MANIFEST_VERSION: u16 = 2;
const MANIFEST_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckpointInfo {
    pub sequence: u64,
    pub checkpoint_lsn: u64,
    pub live_objects: usize,
    pub segment_bytes: u64,
    pub slot: u8,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct CheckpointMetadata {
    pub collection_ids: Vec<(String, u16)>,
    pub next_collection_id: u16,
    pub next_object_ids: Vec<(u16, u32)>,
    pub schemas: Vec<Schema>,
    pub compiled_schemas: Vec<CompiledSchema>,
    pub current_schema_versions: Vec<(String, u32)>,
    pub scalar_indexes: Vec<(String, Vec<ScalarIndexDefinition>)>,
    pub vector_indexes: Vec<(String, Vec<VectorIndexDefinition>)>,
}

#[derive(Debug, Clone)]
pub(crate) struct CheckpointImage {
    pub sequence: u64,
    pub checkpoint_lsn: u64,
    pub metadata: CheckpointMetadata,
    pub records: Vec<(ObjRef, Arc<[u8]>)>,
    /// Further records, kept in a file of their own until the image is
    /// written, so that an image of a large database is not all in memory.
    pub record_spool: Option<Arc<RecordSpool>>,
    pub indexes: Vec<CheckpointIndex>,
    pub typed_segments: Vec<Arc<[u8]>>,
    /// Further encoded segments, after those held, kept in a file of their
    /// own until the image is written.
    pub segment_spool: Option<Arc<SegmentSpool>>,
}

/// Encoded column segments written to a file as they are built, to be read
/// back one at a time when the checkpoint that holds them is written. The
/// file is removed when the spool is dropped.
pub(crate) struct SegmentSpool {
    filesystem: Arc<dyn FileSystem>,
    path: PathBuf,
    file: Option<Box<dyn FileHandle>>,
    /// Where each segment is in the file, and what its header says of it.
    /// One carried over from the checkpoint being replaced is not in the
    /// file: its place is where it is in that checkpoint.
    entries: Vec<(u64, TypedSegmentDescriptor)>,
    /// For each entry, whether its place is in the checkpoint being
    /// replaced.
    carried: Vec<bool>,
    /// The checkpoint being replaced, when segments are carried from it.
    base: Option<PathBuf>,
    written: u64,
}

impl std::fmt::Debug for SegmentSpool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SegmentSpool")
            .field("path", &self.path)
            .field("segments", &self.entries.len())
            .field("bytes", &self.written)
            .finish()
    }
}

impl SegmentSpool {
    pub(crate) fn create(filesystem: Arc<dyn FileSystem>, path: PathBuf) -> OQLResult<Self> {
        let file = filesystem.create(&path).map_err(|error| {
            OQLError::storage_error(&format!("create segment spool: {error}"), None)
        })?;
        Ok(Self {
            filesystem,
            path,
            file: Some(file),
            entries: Vec::new(),
            carried: Vec::new(),
            base: None,
            written: 0,
        })
    }

    /// Segments may be carried over from the checkpoint at `base`.
    pub(crate) fn carry_from(&mut self, base: PathBuf) {
        self.base = Some(base);
    }

    pub(crate) fn carries(&self) -> bool {
        self.base.is_some()
    }

    /// A segment that the checkpoint being replaced holds at `offset`,
    /// exactly as it is wanted. It is not written here.
    pub(crate) fn push_carried(&mut self, offset: u64, descriptor: TypedSegmentDescriptor) -> OQLResult<()> {
        if self.base.is_none() {
            return Err(OQLError::storage_error(
                "a segment is carried from no checkpoint",
                None,
            ));
        }
        self.entries.push((offset, descriptor));
        self.carried.push(true);
        Ok(())
    }

    pub(crate) fn push(&mut self, segment: &[u8]) -> OQLResult<()> {
        let descriptor = TypedSegment::descriptor(segment)?;
        if descriptor.encoded_len != segment.len() {
            return Err(OQLError::storage_error(
                "an encoded segment is not the length its header states",
                None,
            ));
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| OQLError::storage_error("segment spool is closed", None))?;
        write_all_handle(file.as_mut(), segment)?;
        self.entries.push((self.written, descriptor));
        self.carried.push(false);
        self.written += segment.len() as u64;
        Ok(())
    }

    /// Hand everything to the file; nothing more is pushed after this.
    pub(crate) fn finish(mut self) -> OQLResult<Self> {
        if let Some(mut file) = self.file.take() {
            file.flush().map_err(|error| {
                OQLError::storage_error(&format!("flush segment spool: {error}"), None)
            })?;
        }
        self.file = Some(self.filesystem.open(&self.path).map_err(|error| {
            OQLError::storage_error(&format!("open segment spool: {error}"), None)
        })?);
        Ok(self)
    }

    /// How many rows the segments hold between them.
    pub(crate) fn rows(&self) -> usize {
        self.entries.iter().map(|(_, descriptor)| descriptor.row_count).sum()
    }

    /// A stretch of a segment: `len` bytes starting `at` bytes into it.
    fn read_part(&self, number: usize, at: usize, len: usize) -> OQLResult<Vec<u8>> {
        let (offset, descriptor) = self
            .entries
            .get(number)
            .ok_or_else(|| OQLError::storage_error("segment spool has no such segment", None))?;
        if at.checked_add(len).is_none_or(|end| end > descriptor.encoded_len) {
            return Err(OQLError::storage_error("a stretch lies outside its segment", None));
        }
        if self.carried.get(number).copied().unwrap_or(false) {
            let base = self
                .base
                .as_ref()
                .ok_or_else(|| OQLError::storage_error("a segment is carried from no checkpoint", None))?;
            return read_file_range(self.filesystem.as_ref(), base, *offset as usize + at, len);
        }
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| OQLError::storage_error("segment spool is closed", None))?;
        read_exact_at(file.as_ref(), *offset as usize + at, len)
    }

    fn read(&self, number: usize) -> OQLResult<Arc<[u8]>> {
        let (offset, descriptor) = self
            .entries
            .get(number)
            .ok_or_else(|| OQLError::storage_error("segment spool has no such segment", None))?;
        if self.carried.get(number).copied().unwrap_or(false) {
            let base = self
                .base
                .as_ref()
                .ok_or_else(|| OQLError::storage_error("a segment is carried from no checkpoint", None))?;
            return Ok(Arc::from(read_file_range(
                self.filesystem.as_ref(),
                base,
                *offset as usize,
                descriptor.encoded_len,
            )?));
        }
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| OQLError::storage_error("segment spool is closed", None))?;
        Ok(Arc::from(read_exact_at(file.as_ref(), *offset as usize, descriptor.encoded_len)?))
    }
}

impl Drop for SegmentSpool {
    fn drop(&mut self) {
        self.file = None;
        let _ = self.filesystem.remove(&self.path);
    }
}

/// The encoded segments of an image being written, those held and then
/// those spooled, by their number in the image.
struct ImageSegments<'a> {
    held: &'a [Arc<[u8]>],
    spooled: Option<&'a SegmentSpool>,
}

impl<'a> ImageSegments<'a> {
    fn of(image: &'a CheckpointImage) -> Self {
        Self { held: &image.typed_segments, spooled: image.segment_spool.as_deref() }
    }

    fn len(&self) -> usize {
        self.held.len() + self.spooled.map_or(0, |spool| spool.entries.len())
    }

    fn descriptor(&self, number: usize) -> OQLResult<TypedSegmentDescriptor> {
        match self.held.get(number) {
            Some(segment) => TypedSegment::descriptor(segment),
            None => self
                .spooled
                .and_then(|spool| spool.entries.get(number - self.held.len()))
                .map(|(_, descriptor)| *descriptor)
                .ok_or_else(|| OQLError::storage_error("an image has no such segment", None)),
        }
    }

    /// Where the checkpoint being replaced holds the segment, when the
    /// segment is carried over from it.
    fn carried(&self, number: usize) -> Option<u64> {
        let spool = self.spooled?;
        let at = number.checked_sub(self.held.len())?;
        spool
            .carried
            .get(at)
            .copied()
            .unwrap_or(false)
            .then(|| spool.entries[at].0)
    }

    /// Which rows the segment holds, by reference and by id, from the part
    /// of it that says so: its columns are neither read nor decoded.
    fn identity(&self, number: usize) -> OQLResult<TypedSegmentIdentity> {
        let descriptor = self.descriptor(number)?;
        let bytes = match self.held.get(number) {
            Some(segment) => segment
                .get(TYPED_HEADER_LEN..TYPED_HEADER_LEN + descriptor.lookup_len)
                .ok_or_else(|| OQLError::storage_error("a held segment is shorter than its header states", None))?
                .to_vec(),
            None => self
                .spooled
                .ok_or_else(|| OQLError::storage_error("an image has no such segment", None))?
                .read_part(number - self.held.len(), TYPED_HEADER_LEN, descriptor.lookup_len)?,
        };
        TypedSegment::open_identity(descriptor, Arc::from(bytes))
    }

    /// The segment's bytes, read from the spool if that is where it is.
    fn bytes(&self, number: usize) -> OQLResult<Arc<[u8]>> {
        match self.held.get(number) {
            Some(segment) => Ok(segment.clone()),
            None => self
                .spooled
                .ok_or_else(|| OQLError::storage_error("an image has no such segment", None))?
                .read(number - self.held.len()),
        }
    }
}

/// Records written to a file as they are produced, to be read back one at
/// a time when the checkpoint that holds them is written. What stays in
/// memory is where each is, not what it holds. The file is removed when
/// the spool is dropped.
pub(crate) struct RecordSpool {
    filesystem: Arc<dyn FileSystem>,
    path: PathBuf,
    file: Option<Box<dyn FileHandle>>,
    /// Each record's reference, offset in the file, length and checksum.
    entries: Vec<(ObjRef, u64, u32, u32)>,
    /// The same for each record carried over from the checkpoint being
    /// replaced, where the offset is its place in that checkpoint. These
    /// are not in the file.
    carried: Vec<(ObjRef, u64, u32, u32)>,
    /// The checkpoint being replaced, when records are carried from it.
    base: Option<PathBuf>,
    written: u64,
    /// Bytes not yet handed to the file.
    pending: Vec<u8>,
}

impl std::fmt::Debug for RecordSpool {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RecordSpool")
            .field("path", &self.path)
            .field("records", &self.entries.len())
            .field("bytes", &self.written)
            .finish()
    }
}

impl RecordSpool {
    const PENDING_BYTES: usize = 1 << 20;

    pub(crate) fn create(filesystem: Arc<dyn FileSystem>, path: PathBuf) -> OQLResult<Self> {
        let file = filesystem.create(&path).map_err(|error| {
            OQLError::storage_error(&format!("create record spool: {error}"), None)
        })?;
        Ok(Self {
            filesystem,
            path,
            file: Some(file),
            entries: Vec::new(),
            carried: Vec::new(),
            base: None,
            written: 0,
            pending: Vec::with_capacity(Self::PENDING_BYTES),
        })
    }

    /// Records may be carried over from the checkpoint at `base`.
    pub(crate) fn carry_from(&mut self, base: PathBuf) {
        self.base = Some(base);
    }

    /// A record that the checkpoint being replaced holds at `offset`,
    /// exactly as it is wanted. It is not written here.
    pub(crate) fn push_carried(&mut self, object_ref: ObjRef, offset: u64, length: u32, checksum: u32) -> OQLResult<()> {
        if self.base.is_none() {
            return Err(OQLError::storage_error("a record is carried from no checkpoint", None));
        }
        self.carried.push((object_ref, offset, length, checksum));
        Ok(())
    }

    pub(crate) fn push(&mut self, object_ref: ObjRef, record: &[u8]) -> OQLResult<()> {
        let offset = self.written + self.pending.len() as u64;
        self.entries.push((
            object_ref,
            offset,
            as_u32(record.len(), "object record")?,
            crc32fast::hash(record),
        ));
        self.pending.extend_from_slice(record);
        if self.pending.len() >= Self::PENDING_BYTES {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> OQLResult<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| OQLError::storage_error("record spool is closed", None))?;
        write_all_handle(file.as_mut(), &self.pending)?;
        self.written += self.pending.len() as u64;
        self.pending.clear();
        Ok(())
    }

    /// Hand everything to the file; nothing more is pushed after this.
    pub(crate) fn finish(mut self) -> OQLResult<Self> {
        self.flush()?;
        self.pending = Vec::new();
        if let Some(mut file) = self.file.take() {
            file.flush().map_err(|error| {
                OQLError::storage_error(&format!("flush record spool: {error}"), None)
            })?;
        }
        // Read back through a handle opened for reading.
        self.file = Some(self.filesystem.open(&self.path).map_err(|error| {
            OQLError::storage_error(&format!("open record spool: {error}"), None)
        })?);
        Ok(self)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len() + self.carried.len()
    }

    fn read(&self, offset: u64, length: u32) -> OQLResult<Vec<u8>> {
        let file = self
            .file
            .as_ref()
            .ok_or_else(|| OQLError::storage_error("record spool is closed", None))?;
        read_exact_at(file.as_ref(), offset as usize, length as usize)
    }
}

impl Drop for RecordSpool {
    fn drop(&mut self) {
        self.file = None;
        let _ = self.filesystem.remove(&self.path);
    }
}

/// A record of an image being written: held in memory, in the spool, or
/// in the checkpoint being replaced.
enum ImageRecord<'a> {
    Held(&'a [u8]),
    Spooled { offset: u64, length: u32, checksum: u32 },
    Carried { offset: u64, length: u32, checksum: u32 },
}

impl ImageRecord<'_> {
    fn len(&self) -> usize {
        match self {
            ImageRecord::Held(record) => record.len(),
            ImageRecord::Spooled { length, .. } | ImageRecord::Carried { length, .. } => *length as usize,
        }
    }

    fn checksum(&self) -> u32 {
        match self {
            ImageRecord::Held(record) => crc32fast::hash(record),
            ImageRecord::Spooled { checksum, .. } | ImageRecord::Carried { checksum, .. } => *checksum,
        }
    }
}

pub(crate) struct DecodedCheckpoint {
    pub sequence: u64,
    pub checkpoint_lsn: u64,
    pub metadata: CheckpointMetadata,
    pub indexes: SegmentIndexReader,
    pub records: SegmentRecordReader,
    pub typed_segment_descriptors: Vec<TypedSegmentFileDescriptor>,
    pub typed_segments: Vec<Arc<TypedSegmentHandle>>,
    pub typed_locator: Option<TypedLocatorLeaf>,
}

#[derive(Clone)]
pub(crate) struct TypedLocatorLeaf {
    collections: HashMap<u16, (usize, usize)>,
    storage: TypedLocatorStorage,
    slot_width: usize,
    page_slots: usize,
    len: usize,
    fences: Vec<TypedLocatorFence>,
}

#[derive(Clone)]
enum TypedLocatorStorage {
    Resident(Arc<[u8]>),
    File {
        file: Arc<dyn FileHandle>,
        base_offset: usize,
        cache: Arc<Mutex<LocatorPageCache>>,
    },
}

#[derive(Default)]
struct LocatorPageCache {
    pages: HashMap<usize, Arc<[u8]>>,
    order: VecDeque<usize>,
}

#[derive(Clone)]
pub(crate) struct TypedLocatorFence {
    pub segment_index: usize,
    pub first: String,
    pub last: String,
}

impl TypedLocatorLeaf {
    pub(crate) fn get(&self, object_ref: ObjRef) -> OQLResult<Option<(usize, usize)>> {
        let Some((start, slots)) = self.collections.get(&object_ref.collection_id()).copied()
        else {
            return Ok(None);
        };
        let object_id = object_ref.object_id() as usize;
        if object_id >= slots {
            return Ok(None);
        }
        let packed = if self.page_slots == 0 {
            let offset = start
                .checked_add(object_id.checked_mul(self.slot_width).ok_or_else(|| {
                    OQLError::storage_error("typed locator offset overflow", None)
                })?)
                .ok_or_else(|| OQLError::storage_error("typed locator offset overflow", None))?;
            let TypedLocatorStorage::Resident(bytes) = &self.storage else {
                return Err(OQLError::storage_error(
                    "legacy typed locator cannot be file-backed",
                    None,
                ));
            };
            match self.slot_width {
                4 => u64::from(get_u32(bytes, offset)?),
                8 => get_u64(bytes, offset)?,
                _ => {
                    return Err(OQLError::storage_error(
                        "typed locator has an invalid slot width",
                        None,
                    ))
                }
            }
        } else {
            let page = object_id / self.page_slots;
            let within = object_id % self.page_slots;
            let page_start = start
                .checked_add(
                    page.checked_mul(LOCATOR_PAGE_HEADER_LEN + self.page_slots * self.slot_width)
                        .ok_or_else(|| {
                            OQLError::storage_error("typed locator page offset overflow", None)
                        })?,
                )
                .ok_or_else(|| OQLError::storage_error("typed locator offset overflow", None))?;
            let expected_slots = self.page_slots.min(slots - page * self.page_slots);
            let payload = self.locator_page(page_start, expected_slots)?;
            match self.slot_width {
                4 => u64::from(get_u32(&payload, within * 4)?),
                8 => get_u64(&payload, within * 8)?,
                _ => {
                    return Err(OQLError::storage_error(
                        "typed locator has an invalid slot width",
                        None,
                    ))
                }
            }
        };
        Ok(unpack_typed_location(packed))
    }

    fn locator_page(&self, page_start: usize, slots: usize) -> OQLResult<Arc<[u8]>> {
        let payload_len = slots
            .checked_mul(self.slot_width)
            .ok_or_else(|| OQLError::storage_error("typed locator page length overflow", None))?;
        match &self.storage {
            TypedLocatorStorage::Resident(bytes) => {
                let header_end = page_start + LOCATOR_PAGE_HEADER_LEN;
                let payload_end = header_end.checked_add(payload_len).ok_or_else(|| {
                    OQLError::storage_error("typed locator page length overflow", None)
                })?;
                let payload = bytes.get(header_end..payload_end).ok_or_else(|| {
                    OQLError::storage_error("typed locator page is truncated", None)
                })?;
                Ok(Arc::from(payload))
            }
            TypedLocatorStorage::File {
                file,
                base_offset,
                cache,
            } => {
                if let Some(page) = cache
                    .lock()
                    .map_err(|_| OQLError::generic("typed locator cache lock poisoned"))?
                    .pages
                    .get(&page_start)
                    .cloned()
                {
                    return Ok(page);
                }
                let absolute = base_offset.checked_add(page_start).ok_or_else(|| {
                    OQLError::storage_error("typed locator file offset overflow", None)
                })?;
                let encoded = read_exact_at(
                    file.as_ref(),
                    absolute,
                    LOCATOR_PAGE_HEADER_LEN + payload_len,
                )?;
                if get_u16(&encoded, 4)? as usize != slots
                    || crc32fast::hash(&encoded[LOCATOR_PAGE_HEADER_LEN..]) != get_u32(&encoded, 0)?
                {
                    return Err(OQLError::storage_error(
                        "typed locator page checksum is invalid",
                        None,
                    ));
                }
                let page: Arc<[u8]> = Arc::from(&encoded[LOCATOR_PAGE_HEADER_LEN..]);
                let mut cache = cache
                    .lock()
                    .map_err(|_| OQLError::generic("typed locator cache lock poisoned"))?;
                if cache.pages.len() == LOCATOR_PAGE_CACHE_CAPACITY {
                    if let Some(evicted) = cache.order.pop_front() {
                        cache.pages.remove(&evicted);
                    }
                }
                cache.order.push_back(page_start);
                cache.pages.insert(page_start, page.clone());
                Ok(page)
            }
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.len
    }

    pub(crate) fn fences(&self) -> &[TypedLocatorFence] {
        &self.fences
    }

    pub(crate) fn cached_page_stats(&self) -> OQLResult<(usize, usize)> {
        match &self.storage {
            TypedLocatorStorage::Resident(bytes) => Ok((0, bytes.len())),
            TypedLocatorStorage::File { cache, .. } => {
                let cache = cache
                    .lock()
                    .map_err(|_| OQLError::generic("typed locator cache lock poisoned"))?;
                Ok((
                    cache.pages.len(),
                    cache.pages.values().map(|page| page.len()).sum(),
                ))
            }
        }
    }
}

/// What a segment's header takes, before the part that names its rows.
const TYPED_HEADER_LEN: usize = 64;
/// A segment's ids are read a piece at a time this many times before they
/// are all read at once.
const PIECES_BEFORE_WHOLE: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TypedSegmentFileDescriptor {
    pub offset: usize,
    pub descriptor: TypedSegmentDescriptor,
}

pub(crate) struct TypedSegmentHandle {
    descriptor: TypedSegmentDescriptor,
    identity: Mutex<Option<TypedSegmentIdentity>>,
    decoded: Arc<Mutex<Option<Arc<TypedSegment>>>>,
    file: Option<Arc<dyn FileHandle>>,
    offset: usize,
    /// How to read a segment written in blocks a piece at a time.
    blocks: std::sync::OnceLock<SegmentBlocks>,
    /// The blocks decoded for single rows, while the whole segment is not.
    decoded_blocks: std::sync::OnceLock<Box<[DecodedSlot]>>,
    blocks_decoded: std::sync::atomic::AtomicUsize,
    /// How often its ids have been asked for a piece at a time.
    pieces_asked: std::sync::atomic::AtomicUsize,
}

/// Holds a decoded segment, or a block of one, until it is let go.
type DecodedSlot = Arc<Mutex<Option<Arc<TypedSegment>>>>;

impl TypedSegmentHandle {
    pub(crate) fn resident(segment: TypedSegment) -> Self {
        let row_count = segment.row_count();
        Self {
            descriptor: TypedSegmentDescriptor {
                format_version: 0,
                authoritative: segment.authoritative,
                collection_id: segment.collection_id,
                schema_version: segment.schema_version,
                row_count,
                column_count: segment.columns.len(),
                lookup_len: 0,
                identity_len: 0,
                lookup_checksum: None,
                encoded_len: 0,
            },
            identity: Mutex::new(None),
            decoded: Arc::new(Mutex::new(Some(Arc::new(segment)))),
            file: None,
            offset: 0,
            blocks: Default::default(),
            decoded_blocks: Default::default(),
            blocks_decoded: Default::default(),
            pieces_asked: Default::default(),
        }
    }

    fn file_backed(
        file: Arc<dyn FileHandle>,
        location: TypedSegmentFileDescriptor,
        audit: bool,
    ) -> OQLResult<Self> {
        let identity = if audit {
            let identity_bytes = read_exact_at(
                file.as_ref(),
                location.offset + TYPED_HEADER_LEN,
                location.descriptor.lookup_len,
            )?;
            Some(TypedSegment::decode_identity(
                location.descriptor,
                Arc::from(identity_bytes),
            )?)
        } else {
            None
        };
        Ok(Self {
            descriptor: location.descriptor,
            identity: Mutex::new(identity),
            decoded: Arc::new(Mutex::new(None)),
            file: Some(file),
            offset: location.offset,
            blocks: Default::default(),
            decoded_blocks: Default::default(),
            blocks_decoded: Default::default(),
            pieces_asked: Default::default(),
        })
    }

    pub(crate) fn authoritative(&self) -> bool {
        self.descriptor.authoritative
    }

    /// Where the segment is in its checkpoint, and what its header says
    /// of it, when it is encoded the way segments are written now. `None`
    /// for one held only in memory or written in an older form.
    pub(crate) fn place(&self) -> Option<(u64, TypedSegmentDescriptor)> {
        self.file.as_ref()?;
        TypedSegment::written_as_now(&self.descriptor).then_some((self.offset as u64, self.descriptor))
    }

    /// The segment exactly as its file holds it, when it is encoded the
    /// way segments are written now. `None` for one held only in memory
    /// or written in an older form.
    pub(crate) fn encoded(&self) -> OQLResult<Option<Vec<u8>>> {
        let Some(file) = self.file.as_ref() else {
            return Ok(None);
        };
        if !TypedSegment::written_as_now(&self.descriptor) {
            return Ok(None);
        }
        Ok(Some(read_exact_at(file.as_ref(), self.offset, self.descriptor.encoded_len)?))
    }

    pub(crate) fn collection_id(&self) -> u16 {
        self.descriptor.collection_id
    }

    pub(crate) fn schema_version(&self) -> u32 {
        self.descriptor.schema_version
    }

    pub(crate) fn row_count(&self) -> usize {
        self.descriptor.row_count
    }

    pub(crate) fn has_blob_columns(&self) -> bool {
        TypedSegment::has_blob_columns(&self.descriptor)
    }

    pub(crate) fn column_count(&self) -> usize {
        self.descriptor.column_count
    }

    pub(crate) fn identity_bytes(&self) -> usize {
        self.identity.lock().map_or(0, |identity| {
            usize::from(identity.is_some()) * self.descriptor.lookup_len
        }) + self.blocks.get().map_or(0, SegmentBlocks::held_bytes)
    }

    pub(crate) fn is_loaded(&self) -> OQLResult<bool> {
        self.decoded
            .lock()
            .map(|decoded| decoded.is_some())
            .map_err(|_| OQLError::generic("typed segment cache lock poisoned"))
    }

    pub(crate) fn object_ref(&self, row: usize) -> OQLResult<ObjRef> {
        if let Some(object_ref) =
            self.paged(|blocks, read| blocks.object_ref(row, read))?
        {
            return Ok(object_ref);
        }
        if let Some(object_ref) = self.with_identity(|identity| identity.object_ref(row))? {
            return Ok(object_ref);
        }
        self.load()?
            .object_refs
            .get(row)
            .copied()
            .ok_or_else(|| OQLError::storage_error("typed row is out of bounds", None))
    }

    /// Add the references of a run of rows to `into`, finding where they
    /// are held once for the run and not once for each row.
    pub(crate) fn object_refs(
        &self,
        rows: std::ops::Range<usize>,
        into: &mut Vec<ObjRef>,
    ) -> OQLResult<()> {
        let paged = self.paged(|blocks, read| blocks.object_refs(rows.clone(), read, into))?;
        if paged.is_some() {
            return Ok(());
        }
        let identified = self.with_identity(|identity| {
            for row in rows.clone() {
                into.push(identity.object_ref(row)?);
            }
            Ok(())
        })?;
        if identified.is_some() {
            return Ok(());
        }
        let segment = self.load()?;
        let held = segment
            .object_refs
            .get(rows)
            .ok_or_else(|| OQLError::storage_error("typed row is out of bounds", None))?;
        into.extend_from_slice(held);
        Ok(())
    }

    pub(crate) fn document_id(&self, row: usize) -> OQLResult<String> {
        if let Some(id) = self.paged(|blocks, read| blocks.document_id(row, read))? {
            return Ok(id);
        }
        if let Some(id) =
            self.with_identity(|identity| Ok(identity.document_id(row)?.to_owned()))?
        {
            return Ok(id);
        }
        self.load()?
            .document_ids
            .get(row)
            .cloned()
            .ok_or_else(|| OQLError::storage_error("typed row is out of bounds", None))
    }

    pub(crate) fn find_document_id(&self, id: &str) -> OQLResult<Option<usize>> {
        if let Some(row) = self.paged(|blocks, read| blocks.find_document_id(id, read))? {
            return Ok(row);
        }
        if let Some(row) = self.with_identity(|identity| identity.find_document_id(id))? {
            return Ok(row);
        }
        Ok(self
            .load()?
            .document_ids
            .binary_search_by(|candidate| candidate.as_str().cmp(id))
            .ok())
    }

    pub(crate) fn first_document_id(&self) -> OQLResult<Option<String>> {
        (self.row_count() > 0)
            .then(|| self.document_id(0))
            .transpose()
    }

    pub(crate) fn last_document_id(&self) -> OQLResult<Option<String>> {
        (self.row_count() > 0)
            .then(|| self.document_id(self.row_count() - 1))
            .transpose()
    }

    pub(crate) fn document_version(&self, row: usize) -> OQLResult<u64> {
        if self.identity_has_row_metadata() {
            if let Some(version) = self.with_identity(|identity| identity.document_version(row))? {
                return Ok(version);
            }
        }
        let (segment, row) = self.row(row)?;
        segment
            .document_versions
            .get(row)
            .copied()
            .ok_or_else(|| OQLError::storage_error("typed row is out of bounds", None))
    }

    pub(crate) fn created_at(&self, row: usize) -> OQLResult<chrono::DateTime<chrono::Utc>> {
        if self.identity_has_row_metadata() {
            if let Some(created_at) = self.with_identity(|identity| identity.created_at(row))? {
                return Ok(created_at);
            }
        }
        let (segment, row) = self.row(row)?;
        segment
            .created_at
            .get(row)
            .copied()
            .ok_or_else(|| OQLError::storage_error("typed row is out of bounds", None))
    }

    pub(crate) fn updated_at(&self, row: usize) -> OQLResult<chrono::DateTime<chrono::Utc>> {
        if self.identity_has_row_metadata() {
            if let Some(updated_at) = self.with_identity(|identity| identity.updated_at(row))? {
                return Ok(updated_at);
            }
        }
        let (segment, row) = self.row(row)?;
        segment
            .updated_at
            .get(row)
            .copied()
            .ok_or_else(|| OQLError::storage_error("typed row is out of bounds", None))
    }

    fn identity_has_row_metadata(&self) -> bool {
        self.descriptor.format_version > 0
            && self.descriptor.lookup_len == self.descriptor.identity_len
    }

    fn with_identity<T>(
        &self,
        use_identity: impl FnOnce(&TypedSegmentIdentity) -> OQLResult<T>,
    ) -> OQLResult<Option<T>> {
        if self.file.is_none() {
            return Ok(None);
        }
        let mut identity = self
            .identity
            .lock()
            .map_err(|_| OQLError::generic("typed identity cache lock poisoned"))?;
        if identity.is_none() {
            let file = self.file.as_ref().expect("file-backed typed segment");
            let bytes = read_exact_at(
                file.as_ref(),
                self.offset + TYPED_HEADER_LEN,
                self.descriptor.lookup_len,
            )?;
            *identity = Some(TypedSegment::open_identity(
                self.descriptor,
                Arc::from(bytes),
            )?);
        }
        use_identity(identity.as_ref().expect("typed identity initialized")).map(Some)
    }

    /// Ask a segment written in blocks for a piece of its lookup prefix.
    /// `None` for any other segment, and for one whose whole prefix is
    /// already in memory, which answers faster. `None` too once it has
    /// been asked often enough that reading the whole prefix is cheaper,
    /// as it is for whatever goes through every row.
    fn paged<T>(
        &self,
        ask: impl FnOnce(&SegmentBlocks, &BodyReader<'_>) -> OQLResult<T>,
    ) -> OQLResult<Option<T>> {
        let Some(file) = self.file.as_ref() else {
            return Ok(None);
        };
        if !SegmentBlocks::written_in(&self.descriptor)
            || self
                .identity
                .lock()
                .map_err(|_| OQLError::generic("typed identity cache lock poisoned"))?
                .is_some()
            || self
                .pieces_asked
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                >= PIECES_BEFORE_WHOLE
        {
            return Ok(None);
        }
        let read = |at: usize, length: usize| {
            read_exact_at(file.as_ref(), self.offset + TYPED_HEADER_LEN + at, length)
        };
        ask(self.open_blocks(&read)?, &read).map(Some)
    }

    fn open_blocks(&self, read: &BodyReader<'_>) -> OQLResult<&SegmentBlocks> {
        if let Some(blocks) = self.blocks.get() {
            return Ok(blocks);
        }
        let blocks = SegmentBlocks::open(self.descriptor, read)?;
        Ok(self.blocks.get_or_init(|| blocks))
    }

    /// The rows to read `row` from, and its place among them: the whole
    /// segment when it is decoded, and otherwise only the block that holds
    /// the row. Once most blocks have been asked for, the whole segment is
    /// decoded.
    pub(crate) fn row(&self, row: usize) -> OQLResult<(Arc<TypedSegment>, usize)> {
        use std::sync::atomic::Ordering;
        if row >= self.descriptor.row_count {
            return Err(OQLError::storage_error("typed row is out of bounds", None));
        }
        if let Some(segment) = self
            .decoded
            .lock()
            .map_err(|_| OQLError::generic("typed segment cache lock poisoned"))?
            .as_ref()
        {
            return Ok((segment.clone(), row));
        }
        let Some(file) = self
            .file
            .as_ref()
            .filter(|_| SegmentBlocks::written_in(&self.descriptor))
        else {
            return Ok((self.load()?, row));
        };
        let count = SegmentBlocks::count(&self.descriptor);
        let (number, within) = SegmentBlocks::place(row);
        let slot = &self
            .decoded_blocks
            .get_or_init(|| (0..count).map(|_| Default::default()).collect())[number];
        let mut held = slot
            .lock()
            .map_err(|_| OQLError::generic("typed block cache lock poisoned"))?;
        if let Some(block) = held.as_ref() {
            return Ok((block.clone(), within));
        }
        if self.blocks_decoded.fetch_add(1, Ordering::Relaxed) >= count / 2 {
            drop(held);
            return Ok((self.load()?, row));
        }
        let read = |at: usize, length: usize| {
            read_exact_at(file.as_ref(), self.offset + TYPED_HEADER_LEN + at, length)
        };
        let (block, bytes) = self.open_blocks(&read)?.block(number, &read)?;
        let block = Arc::new(block);
        *held = Some(block.clone());
        drop(held);
        segments_loaded().note(Arc::downgrade(slot), bytes);
        Ok((block, within))
    }

    /// Let go of what has been decoded of this segment. It is in its file,
    /// and is decoded again if it is wanted. A segment with no file behind
    /// it keeps what it has.
    pub(crate) fn forget(&self) {
        if self.file.is_none() {
            return;
        }
        if let Ok(mut decoded) = self.decoded.lock() {
            *decoded = None;
        }
        for slot in self.decoded_blocks.get().into_iter().flatten() {
            if let Ok(mut block) = slot.lock() {
                *block = None;
            }
        }
        self.blocks_decoded
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn load(&self) -> OQLResult<Arc<TypedSegment>> {
        let mut decoded = self
            .decoded
            .lock()
            .map_err(|_| OQLError::generic("typed segment cache lock poisoned"))?;
        if let Some(segment) = decoded.as_ref() {
            return Ok(segment.clone());
        }
        let file = self.file.as_ref().ok_or_else(|| {
            OQLError::storage_error("typed segment has no resident or file source", None)
        })?;
        let bytes = read_exact_at(file.as_ref(), self.offset, self.descriptor.encoded_len)?;
        let segment = Arc::new(TypedSegment::decode(&bytes)?);
        *decoded = Some(segment.clone());
        // Let go of this one's lock before another segment's is taken.
        drop(decoded);
        for slot in self.decoded_blocks.get().into_iter().flatten() {
            if let Ok(mut block) = slot.try_lock() {
                *block = None;
            }
        }
        self.blocks_decoded
            .store(0, std::sync::atomic::Ordering::Relaxed);
        segments_loaded().note(Arc::downgrade(&self.decoded), self.descriptor.encoded_len);
        Ok(segment)
    }
}

/// The column segments decoded from their files and held in memory, across
/// every database this process has open, oldest first.
///
/// A segment decoded once used to stay for good, so a database read for
/// long enough held all its column data in memory. With a limit set, the
/// segments decoded longest ago are let go when the total passes it; they
/// are in their files and are decoded again when next read. A segment
/// that has no file behind it is never among these.
pub(crate) struct SegmentsLoaded {
    /// The most bytes of segments, as encoded, to hold. Zero for no limit.
    limit: std::sync::atomic::AtomicUsize,
    held: Mutex<(usize, std::collections::VecDeque<(std::sync::Weak<Mutex<Option<Arc<TypedSegment>>>>, usize)>)>,
}

pub(crate) fn segments_loaded() -> &'static SegmentsLoaded {
    static LOADED: std::sync::OnceLock<SegmentsLoaded> = std::sync::OnceLock::new();
    LOADED.get_or_init(|| SegmentsLoaded {
        limit: std::sync::atomic::AtomicUsize::new(0),
        held: Mutex::new((0, std::collections::VecDeque::new())),
    })
}

impl SegmentsLoaded {
    /// Hold at most this many bytes of decoded segments; zero for no limit.
    pub(crate) fn set_limit(&self, bytes: usize) {
        self.limit.store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many segments are tracked as held, and their bytes as encoded.
    /// Nothing is tracked while there is no limit.
    pub(crate) fn held(&self) -> (usize, usize) {
        self.held.lock().map_or((0, 0), |held| (held.1.len(), held.0))
    }

    fn note(&self, segment: std::sync::Weak<Mutex<Option<Arc<TypedSegment>>>>, bytes: usize) {
        let limit = self.limit.load(std::sync::atomic::Ordering::Relaxed);
        if limit == 0 {
            return;
        }
        let mut released = Vec::new();
        if let Ok(mut held) = self.held.lock() {
            held.0 += bytes;
            held.1.push_back((segment, bytes));
            // The one just decoded is the last and is never let go here.
            while held.0 > limit && held.1.len() > 1 {
                if let Some((oldest, size)) = held.1.pop_front() {
                    held.0 = held.0.saturating_sub(size);
                    released.push(oldest);
                }
            }
        }
        for oldest in released {
            if let Some(decoded) = oldest.upgrade() {
                if let Ok(mut decoded) = decoded.lock() {
                    *decoded = None;
                }
            }
        }
    }
}

pub(crate) fn open_typed_segment_handles(
    filesystem: &dyn FileSystem,
    path: &Path,
    descriptors: &[TypedSegmentFileDescriptor],
    audit: bool,
) -> OQLResult<Vec<Arc<TypedSegmentHandle>>> {
    let shared_file = descriptors
        .iter()
        .any(|location| location.descriptor.lookup_checksum.is_some())
        .then(|| {
            filesystem
                .open(path)
                .map(Arc::<dyn FileHandle>::from)
                .map_err(|error| {
                    OQLError::storage_error(
                        &format!("open typed checkpoint segments: {error}"),
                        None,
                    )
                })
        })
        .transpose()?;
    descriptors
        .iter()
        .copied()
        .map(|location| {
            if location.descriptor.lookup_checksum.is_some() {
                TypedSegmentHandle::file_backed(
                    shared_file
                        .as_ref()
                        .expect("modern typed segments have a shared file")
                        .clone(),
                    location,
                    audit,
                )
                .map(Arc::new)
            } else {
                let bytes = read_file_range(
                    filesystem,
                    path,
                    location.offset,
                    location.descriptor.encoded_len,
                )?;
                Ok(Arc::new(TypedSegmentHandle::resident(
                    TypedSegment::decode(&bytes)?,
                )))
            }
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SegmentVerification {
    /// Validate only the roots needed to open the checkpoint. Records, index
    /// pages, and typed segments retain checksums that are verified on decode.
    Open,
    /// Stream and validate the complete immutable segment.
    Audit,
}

pub(crate) struct SegmentRecordReader {
    path: PathBuf,
    directory: Vec<u8>,
    entry_count: usize,
    records_start: usize,
    records_len: usize,
}

pub(crate) struct SegmentIndexReader {
    path: PathBuf,
    start: usize,
    len: usize,
    count: usize,
}

impl SegmentIndexReader {
    /// A second reader over the same pages.
    pub(crate) fn again(&self) -> Self {
        Self {
            path: self.path.clone(),
            start: self.start,
            len: self.len,
            count: self.count,
        }
    }

    pub(crate) fn for_each(
        self,
        filesystem: &dyn FileSystem,
        mut visitor: impl FnMut(CheckpointIndexPage) -> OQLResult<()>,
    ) -> OQLResult<()> {
        let mut file = filesystem.open(&self.path).map_err(|error| {
            OQLError::storage_error(&format!("open checkpoint indexes: {error}"), None)
        })?;
        file.seek(SeekFrom::Start(self.start as u64))
            .map_err(|error| {
                OQLError::storage_error(&format!("seek checkpoint indexes: {error}"), None)
            })?;
        let mut consumed = 0usize;
        let mut identities = HashSet::with_capacity(self.count);
        let mut open_identity: Option<(String, String, bool)> = None;
        for _ in 0..self.count {
            let header = read_exact_handle(file.as_mut(), INDEX_BLOCK_HEADER_LEN)?;
            let payload_len = usize::try_from(get_u64(&header, 8)?)
                .map_err(|_| OQLError::storage_error("index block length overflow", None))?;
            let block_len = INDEX_BLOCK_HEADER_LEN
                .checked_add(payload_len)
                .filter(|length| {
                    consumed
                        .checked_add(*length)
                        .is_some_and(|end| end <= self.len)
                })
                .ok_or_else(|| {
                    OQLError::storage_error("checkpoint index block is truncated", None)
                })?;
            let mut page = if header[21] & INDEX_PAGE_ROUTING != 0 {
                let identity_len = (get_u16(&header, 0)? as usize)
                    .checked_add(get_u16(&header, 2)? as usize)
                    .and_then(|length| length.checked_add(INDEX_ROUTING_HEADER_LEN))
                    .filter(|length| *length <= payload_len)
                    .ok_or_else(|| {
                        OQLError::storage_error("index routing prefix length overflow", None)
                    })?;
                let mut routing = read_exact_handle(file.as_mut(), identity_len)?;
                let first_len = get_u32(&routing, identity_len - 16)? as usize;
                let last_len = get_u32(&routing, identity_len - 12)? as usize;
                let key_len = first_len.checked_add(last_len).ok_or_else(|| {
                    OQLError::storage_error("index routing key length overflow", None)
                })?;
                routing.extend_from_slice(&read_exact_handle(file.as_mut(), key_len)?);
                let mut page = decode_index_page_routing(&header, &routing)?;
                let remaining = payload_len.checked_sub(routing.len()).ok_or_else(|| {
                    OQLError::storage_error("checkpoint index routing prefix is truncated", None)
                })?;
                file.seek(SeekFrom::Current(i64::try_from(remaining).map_err(
                    |_| OQLError::storage_error("index page seek length overflow", None),
                )?))
                .map_err(|error| {
                    OQLError::storage_error(&format!("seek checkpoint index page: {error}"), None)
                })?;
                page.routing_only = true;
                page
            } else {
                let payload = read_exact_handle(file.as_mut(), payload_len)?;
                decode_index_page(&header, &payload)?
            };
            page.location = Some(IndexPageLocation {
                path: self.path.clone(),
                offset: self.start + consumed,
                len: block_len,
            });
            let identity = (page.schema.clone(), page.name.clone(), page.unique);
            if page.first {
                if open_identity.is_some()
                    || !identities.insert((page.schema.clone(), page.name.clone()))
                {
                    return Err(OQLError::storage_error(
                        "duplicate or interrupted checkpoint index page chain",
                        None,
                    ));
                }
            } else if open_identity.as_ref() != Some(&identity) {
                return Err(OQLError::storage_error(
                    "checkpoint index page chain changes identity",
                    None,
                ));
            }
            open_identity = (!page.last).then_some(identity);
            visitor(page)?;
            consumed += block_len;
        }
        if consumed != self.len || open_identity.is_some() {
            return Err(OQLError::storage_error(
                "checkpoint index region has trailing bytes",
                None,
            ));
        }
        Ok(())
    }
}

impl SegmentRecordReader {
    pub(crate) fn for_each_chunk(
        self,
        filesystem: &dyn FileSystem,
        chunk_size: usize,
        mut visitor: impl FnMut(Vec<(ObjRef, Arc<[u8]>)>) -> OQLResult<()>,
    ) -> OQLResult<()> {
        if chunk_size == 0 {
            return Err(OQLError::storage_error(
                "checkpoint record chunk size must be positive",
                None,
            ));
        }
        let mut previous = None;
        let mut expected_record_offset = 0usize;
        let mut chunk = Vec::with_capacity(chunk_size.min(self.entry_count));
        let mut record_file = filesystem.open(&self.path).map_err(|error| {
            OQLError::storage_error(&format!("open checkpoint records: {error}"), None)
        })?;
        record_file
            .seek(SeekFrom::Start(self.records_start as u64))
            .map_err(|error| {
                OQLError::storage_error(&format!("seek checkpoint records: {error}"), None)
            })?;
        for index in 0..self.entry_count {
            let entry = index * DIRECTORY_ENTRY_LEN;
            let object_ref = ObjRef::new(get_u64(&self.directory, entry)?);
            let offset = usize::try_from(get_u64(&self.directory, entry + 8)?)
                .map_err(|_| OQLError::storage_error("checkpoint record offset overflow", None))?;
            let length = get_u32(&self.directory, entry + 16)? as usize;
            let record_end = offset
                .checked_add(length)
                .filter(|end| *end <= self.records_len)
                .ok_or_else(|| OQLError::storage_error("checkpoint record is truncated", None))?;
            if object_ref.is_null()
                || previous.is_some_and(|candidate| candidate >= object_ref)
                || offset != expected_record_offset
            {
                return Err(OQLError::storage_error(
                    "checkpoint directory is not ordered or contiguous",
                    None,
                ));
            }
            let record = read_exact_handle(record_file.as_mut(), record_end - offset)?;
            if crc32fast::hash(&record) != get_u32(&self.directory, entry + 20)? {
                return Err(OQLError::storage_error(
                    "checkpoint object record checksum mismatch",
                    None,
                ));
            }
            chunk.push((object_ref, Arc::from(record)));
            if chunk.len() == chunk_size {
                visitor(std::mem::replace(
                    &mut chunk,
                    Vec::with_capacity(chunk_size),
                ))?;
            }
            previous = Some(object_ref);
            expected_record_offset = record_end;
        }
        if !chunk.is_empty() {
            visitor(chunk)?;
        }
        if expected_record_offset != self.records_len {
            return Err(OQLError::storage_error(
                "checkpoint records do not cover their region",
                None,
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct CheckpointIndex {
    pub schema: String,
    pub name: String,
    pub unique: bool,
    pub entries: Vec<(Vec<u8>, Vec<ObjRef>)>,
    /// The index as pages already encoded and kept in a file, in place of
    /// `entries`, so that the index of a large database is never all in
    /// memory.
    pub spooled: Option<SpooledIndexPages>,
}

/// One index's pages, encoded and waiting in a working file.
#[derive(Debug, Clone)]
pub(crate) struct SpooledIndexPages {
    file: Arc<IndexPagesFile>,
    pages: Vec<SpooledIndexPage>,
}

#[derive(Debug, Clone)]
struct SpooledIndexPage {
    /// Where the page is in the working file; or, for a page carried
    /// over, where it is in the checkpoint being replaced.
    offset: u64,
    len: usize,
    first_key: Option<Vec<u8>>,
    last_key: Option<Vec<u8>>,
    carried: bool,
}

/// The working file encoded index pages wait in. Removed when dropped.
struct IndexPagesFile {
    filesystem: Arc<dyn FileSystem>,
    path: PathBuf,
    file: Option<Box<dyn FileHandle>>,
}

impl std::fmt::Debug for IndexPagesFile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("IndexPagesFile").field("path", &self.path).finish()
    }
}

impl Drop for IndexPagesFile {
    fn drop(&mut self) {
        self.file = None;
        let _ = self.filesystem.remove(&self.path);
    }
}

/// Sorts the entries of every index of a checkpoint without holding them
/// all: entries are taken in any order, sorted a bounded amount at a time
/// into runs on disk, and merged into encoded pages.
pub(crate) struct IndexSorter {
    filesystem: Arc<dyn FileSystem>,
    prefix: PathBuf,
    /// Each index's schema, name and whether it is unique, by its number.
    identities: Vec<(String, String, bool)>,
    /// The keys of the entries not yet written to a run, end to end.
    keys: Vec<u8>,
    /// Those entries: index number, where its key is, and the row.
    items: Vec<(u16, u32, u32, ObjRef)>,
    runs: Vec<PathBuf>,
    /// Entries are written to a run once they take about this much.
    run_bytes: usize,
}

/// One sorted run being read back.
struct IndexRun {
    file: Box<dyn FileHandle>,
    offset: usize,
    end: usize,
    buffer: Vec<u8>,
    position: usize,
}

impl IndexRun {
    const READ_BYTES: usize = 64 << 10;

    fn take(&mut self, length: usize) -> OQLResult<&[u8]> {
        if self.buffer.len() - self.position < length {
            let kept = self.buffer.split_off(self.position);
            self.buffer = kept;
            self.position = 0;
            let wanted = (length - self.buffer.len()).max(Self::READ_BYTES).min(self.end - self.offset);
            if self.buffer.len() + wanted < length {
                return Err(OQLError::storage_error("an index run ends inside an entry", None));
            }
            let more = read_exact_at(self.file.as_ref(), self.offset, wanted)?;
            self.offset += wanted;
            self.buffer.extend_from_slice(&more);
        }
        let start = self.position;
        self.position += length;
        Ok(&self.buffer[start..start + length])
    }

    fn next(&mut self) -> OQLResult<Option<(u16, Vec<u8>, ObjRef)>> {
        if self.position == self.buffer.len() && self.offset == self.end {
            return Ok(None);
        }
        let header = self.take(14)?;
        let index = u16::from_le_bytes([header[0], header[1]]);
        let key_len = u32::from_le_bytes([header[2], header[3], header[4], header[5]]) as usize;
        let mut packed = [0u8; 8];
        packed.copy_from_slice(&header[6..14]);
        let key = self.take(key_len)?.to_vec();
        Ok(Some((index, key, ObjRef::new(u64::from_le_bytes(packed)))))
    }
}

impl IndexSorter {
    const RUN_BYTES: usize = 8 << 20;

    pub(crate) fn new(
        filesystem: Arc<dyn FileSystem>,
        prefix: PathBuf,
        identities: Vec<(String, String, bool)>,
    ) -> OQLResult<Self> {
        if identities.len() > u16::MAX as usize {
            return Err(OQLError::storage_error("a checkpoint has too many indexes", None));
        }
        Ok(Self {
            filesystem,
            prefix,
            identities,
            keys: Vec::new(),
            items: Vec::new(),
            runs: Vec::new(),
            run_bytes: Self::RUN_BYTES,
        })
    }

    pub(crate) fn push(&mut self, index: usize, key: &[u8], object_ref: ObjRef) -> OQLResult<()> {
        let offset = as_u32(self.keys.len(), "index sort buffer")?;
        let length = as_u32(key.len(), "index key")?;
        self.keys.extend_from_slice(key);
        self.items.push((index as u16, offset, length, object_ref));
        if self.keys.len() + self.items.len() * std::mem::size_of::<(u16, u32, u32, ObjRef)>()
            >= self.run_bytes
        {
            self.spill()?;
        }
        Ok(())
    }

    fn sort(&mut self) {
        let keys = &self.keys;
        let key = |item: &(u16, u32, u32, ObjRef)| &keys[item.1 as usize..(item.1 + item.2) as usize];
        self.items.sort_unstable_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| key(left).cmp(key(right)))
                .then_with(|| left.3.packed().cmp(&right.3.packed()))
        });
    }

    fn spill(&mut self) -> OQLResult<()> {
        self.sort();
        let path = PathBuf::from(format!("{}.{}", self.prefix.display(), self.runs.len()));
        let mut file = self.filesystem.create(&path).map_err(|error| {
            OQLError::storage_error(&format!("create index run: {error}"), None)
        })?;
        // Named before it is written, so that a failure still removes it.
        self.runs.push(path);
        let mut pending = Vec::with_capacity(1 << 20);
        for (index, offset, length, object_ref) in &self.items {
            pending.extend_from_slice(&index.to_le_bytes());
            pending.extend_from_slice(&length.to_le_bytes());
            pending.extend_from_slice(&object_ref.packed().to_le_bytes());
            pending.extend_from_slice(&self.keys[*offset as usize..(*offset + *length) as usize]);
            if pending.len() >= 1 << 20 {
                write_all_handle(file.as_mut(), &pending)?;
                pending.clear();
            }
        }
        write_all_handle(file.as_mut(), &pending)?;
        file.flush().map_err(|error| {
            OQLError::storage_error(&format!("flush index run: {error}"), None)
        })?;
        self.keys.clear();
        self.items.clear();
        Ok(())
    }

    /// Merge everything taken into the pages of each index, in the order
    /// the indexes were named.
    pub(crate) fn finish(self) -> OQLResult<Vec<CheckpointIndex>> {
        let bases = self.identities.iter().map(|_| None).collect();
        self.finish_over(bases, None, &[])
    }

    /// [`Self::finish`], over the pages each index has in the checkpoint
    /// being replaced. What was taken here is added to those pages, and
    /// what `removed` was given is taken out of them. A page that neither
    /// touches is carried over as it is, unread; a page either touches is
    /// read, changed and written again.
    ///
    /// An entry to be taken out that the pages do not hold means the
    /// pages are not what they were thought to be. That is refused, with
    /// an error [`index_carry_refused`] knows, unless the index is one of
    /// the `lenient`, where such an entry is passed over.
    pub(crate) fn finish_over(
        mut self,
        bases: Vec<Option<Arc<dyn OrderedIndexBase>>>,
        mut removed: Option<IndexSorter>,
        lenient: &[usize],
    ) -> OQLResult<Vec<CheckpointIndex>> {
        self.sort();
        let mut adds = SortedEntries::open(&self)?;
        if let Some(removed) = &mut removed {
            removed.sort();
        }
        let mut gone = match &removed {
            Some(removed) => Some(SortedEntries::open(removed)?),
            None => None,
        };

        let pages_path = PathBuf::from(format!("{}.pages", self.prefix.display()));
        let mut pages_file = IndexPagesFile {
            filesystem: self.filesystem.clone(),
            path: pages_path.clone(),
            file: Some(self.filesystem.create(&pages_path).map_err(|error| {
                OQLError::storage_error(&format!("create index pages: {error}"), None)
            })?),
        };
        let mut written = 0u64;
        let mut spooled: Vec<Vec<SpooledIndexPage>> = Vec::with_capacity(self.identities.len());

        for number in 0..self.identities.len() {
            let (schema, name, unique) = self.identities[number].clone();
            let fixed = INDEX_BLOCK_HEADER_LEN + schema.len() + name.len() + INDEX_ROUTING_HEADER_LEN;
            let passes_over = lenient.contains(&number);
            let mut out = IndexPagesOut {
                file: &mut pages_file,
                written: &mut written,
                schema,
                name,
                unique,
                fixed,
                page: Vec::new(),
                page_len: fixed,
                pages: Vec::new(),
                carried_from: Vec::new(),
            };
            let base = bases
                .get(number)
                .and_then(|base| base.as_ref())
                .and_then(|base| base.file_base());
            if let Some(base) = base {
                let count = base.pages.len();
                for (at, descriptor) in base.pages.iter().enumerate() {
                    let Some(last) = descriptor.last_key.as_deref() else {
                        // A page with no entries has nothing to carry.
                        continue;
                    };
                    let added = adds.key_in(number).is_some_and(|key| key <= last);
                    let taken = gone
                        .as_ref()
                        .and_then(|gone| gone.key_in(number))
                        .is_some_and(|key| key <= last);
                    // A page says of itself whether it is its index's
                    // first, and whether it is the last. It can be carried
                    // only where it would say the same again; the last
                    // page of the base is always written again, since
                    // what follows it is not yet known.
                    let would_be_first = out.pages.is_empty() && out.page.is_empty();
                    if !added && !taken && (at == 0) == would_be_first && at + 1 != count {
                        out.flush()?;
                        out.carry(descriptor, at);
                        continue;
                    }
                    let entries = base
                        .read_page(at)
                        .map_err(|error| OQLError::storage_error(&error, None))?;
                    for (key, postings) in entries.iter() {
                        while adds.key_in(number).is_some_and(|added| added < key.as_slice()) {
                            let (added, rows) = adds.take_key(number)?;
                            out.add(added, rows)?;
                        }
                        let mut postings = postings.clone();
                        if let Some(gone) = gone.as_mut() {
                            while gone.key_in(number).is_some_and(|taken| taken < key.as_slice()) {
                                if !passes_over {
                                    return Err(refuse_index_carry("an entry to take out is not in its page"));
                                }
                                gone.take_key(number)?;
                            }
                            if gone.key_in(number) == Some(key.as_slice()) {
                                let (_, rows) = gone.take_key(number)?;
                                for row in rows {
                                    match postings.iter().position(|held| *held == row) {
                                        Some(held) => {
                                            postings.remove(held);
                                        }
                                        None if passes_over => {}
                                        None => {
                                            return Err(refuse_index_carry(
                                                "a row to take out is not under its key",
                                            ))
                                        }
                                    }
                                }
                            }
                        }
                        if adds.key_in(number) == Some(key.as_slice()) {
                            let (_, rows) = adds.take_key(number)?;
                            postings.extend(rows);
                        }
                        if !postings.is_empty() {
                            out.add(key.clone(), postings)?;
                        }
                    }
                }
            }
            // What is left to add comes after every page of the base.
            while adds.key_in(number).is_some() {
                let (added, rows) = adds.take_key(number)?;
                out.add(added, rows)?;
            }
            if let Some(gone) = gone.as_mut() {
                while gone.key_in(number).is_some() {
                    if !passes_over {
                        return Err(refuse_index_carry("an entry to take out is past every page"));
                    }
                    gone.take_key(number)?;
                }
            }
            // The index's last page says that it is. When everything
            // after a carried page came to nothing, that page is the last
            // after all, and is written again to say so.
            if out.page.is_empty() {
                if let (Some(base), Some(Some(at))) = (base, out.carried_from.last().copied()) {
                    out.pages.pop();
                    out.carried_from.pop();
                    let entries = base
                        .read_page(at)
                        .map_err(|error| OQLError::storage_error(&error, None))?;
                    for (key, postings) in entries.iter() {
                        out.add(key.clone(), postings.clone())?;
                    }
                } else if !out.pages.is_empty() {
                    return Err(refuse_index_carry("an index would end on a page that is not its last"));
                }
            }
            // The last page of the index, which is its only page, and an
            // empty one, when the index has no entries.
            out.emit(true)?;
            spooled.push(out.pages);
        }
        if adds.any_left() || gone.as_ref().is_some_and(|gone| gone.any_left()) {
            return Err(OQLError::storage_error("an index entry names no index", None));
        }
        drop(adds);
        drop(gone);
        if let Some(mut file) = pages_file.file.take() {
            file.flush().map_err(|error| {
                OQLError::storage_error(&format!("flush index pages: {error}"), None)
            })?;
        }
        pages_file.file = Some(self.filesystem.open(&pages_path).map_err(|error| {
            OQLError::storage_error(&format!("open index pages: {error}"), None)
        })?);
        let pages_file = Arc::new(pages_file);
        Ok(self
            .identities
            .iter()
            .zip(spooled)
            .map(|((schema, name, unique), pages)| CheckpointIndex {
                schema: schema.clone(),
                name: name.clone(),
                unique: *unique,
                entries: Vec::new(),
                spooled: Some(SpooledIndexPages { file: pages_file.clone(), pages }),
            })
            .collect())
    }
}

/// What marks the error given when an index cannot be built over the
/// pages of the checkpoint being replaced.
const INDEX_CARRY_REFUSED: &str = "index pages cannot be carried over: ";

fn refuse_index_carry(why: &str) -> OQLError {
    OQLError::storage_error(&format!("{INDEX_CARRY_REFUSED}{why}"), None)
}

/// Whether an error says that an index could not be built over the pages
/// of the checkpoint being replaced. Building it from every row instead
/// is always possible.
pub(crate) fn index_carry_refused(error: &OQLError) -> bool {
    error.to_string().contains(INDEX_CARRY_REFUSED)
}

/// The entries an [`IndexSorter`] was given, in order: by index, then
/// key, then row.
struct SortedEntries<'a> {
    sorter: &'a IndexSorter,
    runs: Vec<IndexRun>,
    /// The smallest entry of each source not yet given, the entries still
    /// in memory being the last source.
    heads: std::collections::BinaryHeap<std::cmp::Reverse<(u16, Vec<u8>, u64, usize)>>,
    next_held: usize,
}

impl<'a> SortedEntries<'a> {
    /// `sorter` must have sorted what it holds in memory.
    fn open(sorter: &'a IndexSorter) -> OQLResult<Self> {
        let mut runs = Vec::with_capacity(sorter.runs.len());
        for path in &sorter.runs {
            let end = sorter.filesystem.file_size(path).map_err(|error| {
                OQLError::storage_error(&format!("inspect index run: {error}"), None)
            })? as usize;
            let file = sorter.filesystem.open(path).map_err(|error| {
                OQLError::storage_error(&format!("open index run: {error}"), None)
            })?;
            runs.push(IndexRun { file, offset: 0, end, buffer: Vec::new(), position: 0 });
        }
        let mut entries = Self { sorter, runs, heads: std::collections::BinaryHeap::new(), next_held: 0 };
        for source in 0..entries.runs.len() {
            if let Some((index, key, object_ref)) = entries.runs[source].next()? {
                entries.heads.push(std::cmp::Reverse((index, key, object_ref.packed(), source)));
            }
        }
        entries.refill_held();
        Ok(entries)
    }

    fn refill_held(&mut self) {
        let held = self.runs.len();
        if let Some((index, offset, length, object_ref)) = self.sorter.items.get(self.next_held) {
            self.heads.push(std::cmp::Reverse((
                *index,
                self.sorter.keys[*offset as usize..(*offset + *length) as usize].to_vec(),
                object_ref.packed(),
                held,
            )));
            self.next_held += 1;
        }
    }

    fn any_left(&self) -> bool {
        !self.heads.is_empty()
    }

    /// The key of the next entry, when it is an entry of this index.
    fn key_in(&self, number: usize) -> Option<&[u8]> {
        self.heads
            .peek()
            .filter(|std::cmp::Reverse(head)| head.0 as usize == number)
            .map(|std::cmp::Reverse(head)| head.1.as_slice())
    }

    fn next(&mut self) -> OQLResult<Option<(u16, Vec<u8>, ObjRef)>> {
        let Some(std::cmp::Reverse((index, key, packed, source))) = self.heads.pop() else {
            return Ok(None);
        };
        if source == self.runs.len() {
            self.refill_held();
        } else if let Some((index, key, object_ref)) = self.runs[source].next()? {
            self.heads.push(std::cmp::Reverse((index, key, object_ref.packed(), source)));
        }
        Ok(Some((index, key, ObjRef::new(packed))))
    }

    /// The next key of this index and every row given under it, each once.
    fn take_key(&mut self, number: usize) -> OQLResult<(Vec<u8>, Vec<ObjRef>)> {
        let Some((_, key, first)) = self.next()? else {
            return Err(OQLError::storage_error("an index has no entry left to take", None));
        };
        let mut rows = vec![first];
        while self.key_in(number) == Some(key.as_slice()) {
            if let Some((_, _, row)) = self.next()? {
                rows.push(row);
            }
        }
        rows.sort_unstable();
        rows.dedup();
        Ok((key, rows))
    }
}

/// How many index pages the compactions of this process carried over as
/// they were, and how many they wrote.
static INDEX_PAGES_CARRIED: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static INDEX_PAGES_WRITTEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How many index pages this process has read from files to answer for
/// an index: lookups, scans and audits, not compactions building over
/// them.
static INDEX_PAGES_READ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

pub(crate) fn index_pages_read() -> u64 {
    INDEX_PAGES_READ.load(std::sync::atomic::Ordering::Relaxed)
}

/// See [`INDEX_PAGES_CARRIED`].
pub(crate) fn index_pages_carried_and_written() -> (u64, u64) {
    (
        INDEX_PAGES_CARRIED.load(std::sync::atomic::Ordering::Relaxed),
        INDEX_PAGES_WRITTEN.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// The pages of one index as they are made: written to the working file,
/// or carried over from the checkpoint being replaced.
struct IndexPagesOut<'a> {
    file: &'a mut IndexPagesFile,
    written: &'a mut u64,
    schema: String,
    name: String,
    unique: bool,
    /// What a page takes before it has any entry.
    fixed: usize,
    /// The page being filled.
    page: Vec<(Vec<u8>, Vec<ObjRef>)>,
    page_len: usize,
    pages: Vec<SpooledIndexPage>,
    /// For each of `pages`, which page of the base it is, when carried.
    carried_from: Vec<Option<usize>>,
}

impl IndexPagesOut<'_> {
    /// Write the page being filled, as the index's last or not.
    fn emit(&mut self, last: bool) -> OQLResult<()> {
        let first = self.pages.is_empty();
        let entries = std::mem::take(&mut self.page);
        let count = entries.len();
        let first_key = entries.first().map(|entry| entry.0.clone());
        let last_key = entries.last().map(|entry| entry.0.clone());
        let block = encode_index_page(
            &CheckpointIndex {
                schema: self.schema.clone(),
                name: self.name.clone(),
                unique: self.unique,
                entries,
                spooled: None,
            },
            0..count,
            first,
            last,
        )?;
        let file = self
            .file
            .file
            .as_mut()
            .ok_or_else(|| OQLError::storage_error("index pages file is closed", None))?;
        write_all_handle(file.as_mut(), &block)?;
        self.pages.push(SpooledIndexPage {
            offset: *self.written,
            len: block.len(),
            first_key,
            last_key,
            carried: false,
        });
        self.carried_from.push(None);
        INDEX_PAGES_WRITTEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        *self.written += block.len() as u64;
        self.page_len = self.fixed;
        Ok(())
    }

    /// Write the page being filled, if it holds anything, so that a
    /// carried page can follow it.
    fn flush(&mut self) -> OQLResult<()> {
        if self.page.is_empty() {
            return Ok(());
        }
        self.emit(false)
    }

    /// Take a page of the base as it is.
    fn carry(&mut self, descriptor: &IndexPageDescriptor, at: usize) {
        INDEX_PAGES_CARRIED.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.pages.push(SpooledIndexPage {
            offset: descriptor.location.offset as u64,
            len: descriptor.location.len,
            first_key: descriptor.first_key.clone(),
            last_key: descriptor.last_key.clone(),
            carried: true,
        });
        self.carried_from.push(Some(at));
    }

    /// Add a key and its rows, which come after every key added so far.
    fn add(&mut self, key: Vec<u8>, mut postings: Vec<ObjRef>) -> OQLResult<()> {
        postings.sort_unstable();
        postings.dedup();
        if postings.is_empty() || (self.unique && postings.len() != 1) {
            return Err(OQLError::storage_error(
                "compaction index violates posting constraints",
                None,
            ));
        }
        // The rule a page of entries held in memory is cut by.
        let entry_len = index_entry_len(&key, &postings)?;
        let first_key_len = self.page.first().map_or(key.len(), |entry| entry.0.len());
        if !self.page.is_empty()
            && self.page_len + entry_len + first_key_len + key.len() > INDEX_PAGE_TARGET_BYTES
        {
            self.emit(false)?;
        }
        self.page_len += entry_len;
        self.page.push((key, postings));
        Ok(())
    }
}

impl Drop for IndexSorter {
    fn drop(&mut self) {
        for path in &self.runs {
            let _ = self.filesystem.remove(path);
        }
    }
}

pub(crate) struct CheckpointIndexPage {
    pub schema: String,
    pub name: String,
    pub unique: bool,
    pub first: bool,
    pub last: bool,
    pub entries: Vec<(Vec<u8>, Vec<ObjRef>)>,
    pub first_key: Option<Vec<u8>>,
    pub last_key: Option<Vec<u8>>,
    pub posting_count: usize,
    routing_only: bool,
    pub location: Option<IndexPageLocation>,
}

impl CheckpointIndexPage {
    pub(crate) fn descriptor(self) -> OQLResult<IndexPageDescriptor> {
        let location = self.location.clone().ok_or_else(|| {
            OQLError::storage_error("checkpoint index page has no file location", None)
        })?;
        Ok(IndexPageDescriptor {
            location,
            first_key: self.first_key,
            last_key: self.last_key,
            cached_entries: (!self.routing_only).then(|| Arc::new(self.entries)),
        })
    }
}

#[derive(Clone)]
pub(crate) struct IndexPageLocation {
    path: PathBuf,
    offset: usize,
    len: usize,
}

#[derive(Clone)]
pub(crate) struct IndexPageDescriptor {
    location: IndexPageLocation,
    first_key: Option<Vec<u8>>,
    last_key: Option<Vec<u8>>,
    cached_entries: Option<Arc<Vec<(Vec<u8>, Vec<ObjRef>)>>>,
}

/// How much the file-backed indexes of one store may keep decoded.
/// Shared by the store and every index of it, so that a budget set later
/// reaches them and the bytes are counted across them all.
#[derive(Default)]
pub(crate) struct IndexPageBound {
    /// The most pages one index keeps; zero for no limit.
    pages: std::sync::atomic::AtomicUsize,
    /// The most bytes the indexes together keep; zero for no limit.
    bytes: std::sync::atomic::AtomicUsize,
    /// The bytes they keep now, of pages read while a limit was set.
    held: std::sync::atomic::AtomicUsize,
}

impl IndexPageBound {
    pub(crate) fn set(&self, pages: usize, bytes: usize) {
        self.pages.store(pages, std::sync::atomic::Ordering::Relaxed);
        self.bytes.store(bytes, std::sync::atomic::Ordering::Relaxed);
    }

    pub(crate) fn held(&self) -> usize {
        self.held.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Count `bytes` kept by something other than a page, if they fit.
    pub(crate) fn take(&self, bytes: usize) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        let most = self.bytes.load(Relaxed);
        if most > 0 && self.held.load(Relaxed) + bytes > most {
            return false;
        }
        self.held.fetch_add(bytes, Relaxed);
        true
    }

    pub(crate) fn give_back(&self, bytes: usize) {
        self.held.fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

/// About what a decoded page takes in memory.
fn decoded_page_bytes(entries: &[(Vec<u8>, Vec<ObjRef>)]) -> usize {
    entries
        .iter()
        .map(|(key, postings)| {
            std::mem::size_of::<(Vec<u8>, Vec<ObjRef>)>()
                + key.capacity()
                + postings.capacity() * std::mem::size_of::<ObjRef>()
        })
        .sum::<usize>()
        + std::mem::size_of::<Vec<(Vec<u8>, Vec<ObjRef>)>>()
}

impl Drop for FileIndexBase {
    /// What this index kept is kept no longer.
    fn drop(&mut self) {
        let order = match self.read_order.get_mut() {
            Ok(order) => order,
            Err(poisoned) => poisoned.into_inner(),
        };
        let bytes = order.iter().map(|(_, bytes)| *bytes).sum::<usize>();
        self.page_limit
            .held
            .fetch_sub(bytes, std::sync::atomic::Ordering::Relaxed);
    }
}

pub(crate) struct FileIndexBase {
    filesystem: Arc<dyn FileSystem>,
    schema: String,
    name: String,
    unique: bool,
    pages: Vec<IndexPageDescriptor>,
    /// Every page states its first and last key, the pages follow one
    /// another in key order, and no page read so far holds keys out of
    /// order, so a key is found by bisection. Cleared for good the moment a
    /// page says otherwise; every read then looks at each entry.
    ordered: std::sync::atomic::AtomicBool,
    page_cache: Mutex<HashMap<usize, Arc<Vec<(Vec<u8>, Vec<ObjRef>)>>>>,
    /// The pages read from the file while a limit was set, oldest first,
    /// each with about what it takes decoded. Pages handed over already
    /// decoded when the index was made are not among them.
    read_order: Mutex<std::collections::VecDeque<(usize, usize)>>,
    /// How much may be kept decoded, shared with the store. Without a
    /// limit every page ever read stays, and in time the whole index is
    /// in memory.
    page_limit: Arc<IndexPageBound>,
}

impl FileIndexBase {
    pub(crate) fn new(
        filesystem: Arc<dyn FileSystem>,
        schema: String,
        name: String,
        unique: bool,
        mut pages: Vec<IndexPageDescriptor>,
        page_limit: Arc<IndexPageBound>,
    ) -> Self {
        let page_cache = pages
            .iter_mut()
            .enumerate()
            .filter_map(|(index, page)| page.cached_entries.take().map(|entries| (index, entries)))
            .collect::<HashMap<_, _>>();
        let ordered = page_cache.values().all(|entries| keys_ascend(entries))
            && pages.iter().all(|page| {
            page.first_key
                .as_deref()
                .zip(page.last_key.as_deref())
                .is_some_and(|(first, last)| first <= last)
        }) && pages
            .windows(2)
            .all(|pair| pair[0].last_key < pair[1].first_key);
        Self {
            ordered: std::sync::atomic::AtomicBool::new(ordered),
            filesystem,
            schema,
            name,
            unique,
            pages,
            page_cache: Mutex::new(page_cache),
            read_order: Mutex::new(std::collections::VecDeque::new()),
            page_limit,
        }
    }

    fn read_page(&self, page_index: usize) -> Result<Arc<Vec<(Vec<u8>, Vec<ObjRef>)>>, String> {
        if let Some(entries) = self
            .page_cache
            .lock()
            .map_err(|_| "checkpoint index page cache lock poisoned".to_string())?
            .get(&page_index)
            .cloned()
        {
            return Ok(entries);
        }
        let descriptor = self
            .pages
            .get(page_index)
            .ok_or_else(|| "checkpoint index page number is invalid".to_string())?;
        INDEX_PAGES_READ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let bytes = read_file_range(
            self.filesystem.as_ref(),
            &descriptor.location.path,
            descriptor.location.offset,
            descriptor.location.len,
        )
        .map_err(|error| error.to_string())?;
        if bytes.len() < INDEX_BLOCK_HEADER_LEN {
            return Err("checkpoint index page is truncated".into());
        }
        let page = decode_index_page(
            &bytes[..INDEX_BLOCK_HEADER_LEN],
            &bytes[INDEX_BLOCK_HEADER_LEN..],
        )
        .map_err(|error| error.to_string())?;
        if page.schema != self.schema || page.name != self.name || page.unique != self.unique {
            return Err("checkpoint index page identity changed after recovery".into());
        }
        if !keys_ascend(&page.entries) {
            self.ordered
                .store(false, std::sync::atomic::Ordering::Relaxed);
        }
        let entries = Arc::new(page.entries);
        let mut cache = self
            .page_cache
            .lock()
            .map_err(|_| "checkpoint index page cache lock poisoned".to_string())?;
        use std::sync::atomic::Ordering::Relaxed;
        let most_pages = self.page_limit.pages.load(Relaxed);
        let most_bytes = self.page_limit.bytes.load(Relaxed);
        if most_pages > 0 || most_bytes > 0 {
            let bytes = decoded_page_bytes(&entries);
            let mut order = self
                .read_order
                .lock()
                .map_err(|_| "checkpoint index page order lock poisoned".to_string())?;
            // This index lets go of its own oldest pages until there is
            // room for the one read, by its own count and by the bytes
            // all the store's indexes hold. Another index that holds
            // much lets go in its turn, when it next reads a page.
            while !order.is_empty()
                && ((most_pages > 0 && order.len() >= most_pages)
                    || (most_bytes > 0 && self.page_limit.held.load(Relaxed) + bytes > most_bytes))
            {
                if let Some((oldest, held)) = order.pop_front() {
                    cache.remove(&oldest);
                    self.page_limit.held.fetch_sub(held, Relaxed);
                }
            }
            order.push_back((page_index, bytes));
            self.page_limit.held.fetch_add(bytes, Relaxed);
        }
        cache.insert(page_index, entries.clone());
        Ok(entries)
    }
}

/// Whether each key of a page is greater than the one before it.
fn keys_ascend(entries: &[(Vec<u8>, Vec<ObjRef>)]) -> bool {
    entries.windows(2).all(|pair| pair[0].0 < pair[1].0)
}

impl FileIndexBase {
    fn is_ordered(&self) -> bool {
        self.ordered.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl FileIndexBase {
    /// Whether every page of this index is in the checkpoint at `path`.
    pub(crate) fn is_in(&self, path: &Path) -> bool {
        self.pages.iter().all(|page| page.location.path == path)
    }
}

impl FileIndexBase {
    /// The entries of a range, in order, until they hold `limit` postings.
    ///
    /// With `within_page` unset the read stops at the end of the page that
    /// reaches the limit, and returns every entry of that page in the
    /// range. Set, it stops at the entry that reaches it, so a read of
    /// twenty rows from a page of thousands copies about twenty entries.
    fn range_entries_cut(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        limit: Option<usize>,
        descending: bool,
        within_page: bool,
    ) -> Result<Vec<(Vec<u8>, Vec<ObjRef>)>, String> {
        let mut entries = Vec::new();
        let before_start = |key: &[u8]| match &start {
            Bound::Included(value) => key < value.as_slice(),
            Bound::Excluded(value) => key <= value.as_slice(),
            Bound::Unbounded => false,
        };
        let within_end = |key: &[u8]| match &end {
            Bound::Included(value) => key <= value.as_slice(),
            Bound::Excluded(value) => key < value.as_slice(),
            Bound::Unbounded => true,
        };
        let mut page_indexes = if self.is_ordered() {
            // The pages the range touches lie together: from the first whose
            // last key reaches the start, to the last whose first key is
            // still within the end.
            let from = self
                .pages
                .partition_point(|page| page.last_key.as_deref().is_some_and(before_start));
            let to = self
                .pages
                .partition_point(|page| page.first_key.as_deref().is_some_and(within_end));
            (from..to.max(from)).collect::<Vec<_>>()
        } else {
            self.pages
                .iter()
                .enumerate()
                .filter_map(|(index, descriptor)| {
                    descriptor
                        .first_key
                        .as_deref()
                        .zip(descriptor.last_key.as_deref())
                        .filter(|(first, last)| page_intersects(first, last, &start, &end))
                        .map(|_| index)
                })
                .collect::<Vec<_>>()
        };
        if descending {
            page_indexes.reverse();
        }
        let mut posting_count = 0usize;
        for page_index in page_indexes {
            let descriptor = &self.pages[page_index];
            let Some((first, last)) = descriptor
                .first_key
                .as_deref()
                .zip(descriptor.last_key.as_deref())
            else {
                continue;
            };
            if !page_intersects(first, last, &start, &end) {
                continue;
            }
            let page = self.read_page(page_index)?;
            if let (true, true, Some(limit)) = (within_page, self.is_ordered(), limit) {
                // Keys within a page are in order too, so the entries
                // wanted are read off its end and nothing else is copied.
                let from = page.partition_point(|(key, _)| before_start(key));
                let to = page.partition_point(|(key, _)| within_end(key));
                let wanted = &page[from..to.max(from)];
                let mut copy = |entry: &(Vec<u8>, Vec<ObjRef>)| {
                    // The first entry is not counted. The caller may be
                    // resuming inside that key, and then keeps only the
                    // postings past where it stopped, which may be none.
                    if !entries.is_empty() {
                        posting_count += entry.1.len();
                    }
                    entries.push(entry.clone());
                    posting_count >= limit
                };
                let full = if descending {
                    wanted.iter().rev().any(&mut copy)
                } else {
                    wanted.iter().any(&mut copy)
                };
                if full {
                    break;
                }
                continue;
            }
            let mut page_entries = if self.is_ordered() {
                // Keys within a page are in order too.
                let from = page.partition_point(|(key, _)| before_start(key));
                let to = page.partition_point(|(key, _)| within_end(key));
                page[from..to.max(from)].to_vec()
            } else {
                page.iter()
                    .filter(|(key, _)| key_in_bounds(key, &start, &end))
                    .cloned()
                    .collect::<Vec<_>>()
            };
            if descending {
                page_entries.reverse();
            }
            posting_count += page_entries
                .iter()
                .map(|(_, postings)| postings.len())
                .sum::<usize>();
            entries.extend(page_entries);
            if limit.is_some_and(|limit| posting_count >= limit) {
                break;
            }
        }
        Ok(entries)
    }
}

impl OrderedIndexBase for FileIndexBase {
    fn file_base(&self) -> Option<&FileIndexBase> {
        Some(self)
    }

    fn search_key(&self, key: &[u8]) -> Result<Vec<ObjRef>, String> {
        if self.is_ordered() {
            let page_index = self
                .pages
                .partition_point(|page| page.last_key.as_deref().is_some_and(|last| last < key));
            let holds = self
                .pages
                .get(page_index)
                .and_then(|page| page.first_key.as_deref())
                .is_some_and(|first| first <= key);
            if !holds {
                return Ok(Vec::new());
            }
            let entries = self.read_page(page_index)?;
            // Reading the page may have found it out of order.
            if self.is_ordered() {
                return Ok(entries
                    .binary_search_by(|(candidate, _)| candidate.as_slice().cmp(key))
                    .map(|position| entries[position].1.clone())
                    .unwrap_or_default());
            }
        }
        let Some(page_index) = self.pages.iter().position(|page| {
            page.first_key
                .as_deref()
                .zip(page.last_key.as_deref())
                .is_some_and(|(first, last)| first <= key && key <= last)
        }) else {
            return Ok(Vec::new());
        };
        Ok(self
            .read_page(page_index)?
            .iter()
            .find_map(|(candidate, postings)| (candidate == key).then(|| postings.clone()))
            .unwrap_or_default())
    }

    fn range_entries(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        limit: Option<usize>,
        descending: bool,
    ) -> Result<Vec<(Vec<u8>, Vec<ObjRef>)>, String> {
        self.range_entries_cut(start, end, limit, descending, false)
    }

    fn range_entries_from(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        limit: Option<usize>,
        descending: bool,
    ) -> Result<Vec<(Vec<u8>, Vec<ObjRef>)>, String> {
        self.range_entries_cut(start, end, limit, descending, true)
    }

    fn visit_range(
        &self,
        start: Bound<Vec<u8>>,
        end: Bound<Vec<u8>>,
        visitor: &mut dyn FnMut(&[u8], &[ObjRef]),
    ) -> Result<(), String> {
        if !self.is_ordered() {
            for (key, postings) in self.range_entries(start, end, None, false)? {
                visitor(&key, &postings);
            }
            return Ok(());
        }
        let before_start = |key: &[u8]| match &start {
            Bound::Included(value) => key < value.as_slice(),
            Bound::Excluded(value) => key <= value.as_slice(),
            Bound::Unbounded => false,
        };
        let within_end = |key: &[u8]| match &end {
            Bound::Included(value) => key <= value.as_slice(),
            Bound::Excluded(value) => key < value.as_slice(),
            Bound::Unbounded => true,
        };
        let from = self
            .pages
            .partition_point(|page| page.last_key.as_deref().is_some_and(before_start));
        let to = self
            .pages
            .partition_point(|page| page.first_key.as_deref().is_some_and(within_end));
        for page_index in from..to.max(from) {
            let page = self.read_page(page_index)?;
            if self.is_ordered() {
                let from = page.partition_point(|(key, _)| before_start(key));
                let to = page.partition_point(|(key, _)| within_end(key));
                for (key, postings) in &page[from..to.max(from)] {
                    visitor(key, postings);
                }
            } else {
                for (key, postings) in page.iter() {
                    if key_in_bounds(key, &start, &end) {
                        visitor(key, postings);
                    }
                }
            }
        }
        Ok(())
    }

    fn visit_entries(
        &self,
        visitor: &mut dyn FnMut(&[u8], &[ObjRef]) -> Result<(), String>,
    ) -> Result<(), String> {
        for page_index in 0..self.pages.len() {
            for (key, postings) in self.read_page(page_index)?.iter() {
                visitor(key, postings)?;
            }
        }
        Ok(())
    }
}

fn key_in_bounds(key: &[u8], start: &Bound<Vec<u8>>, end: &Bound<Vec<u8>>) -> bool {
    let after_start = match start {
        Bound::Included(value) => key >= value.as_slice(),
        Bound::Excluded(value) => key > value.as_slice(),
        Bound::Unbounded => true,
    };
    let before_end = match end {
        Bound::Included(value) => key <= value.as_slice(),
        Bound::Excluded(value) => key < value.as_slice(),
        Bound::Unbounded => true,
    };
    after_start && before_end
}

fn page_intersects(
    first: &[u8],
    last: &[u8],
    start: &Bound<Vec<u8>>,
    end: &Bound<Vec<u8>>,
) -> bool {
    let after_start = match start {
        Bound::Included(value) => last >= value.as_slice(),
        Bound::Excluded(value) => last > value.as_slice(),
        Bound::Unbounded => true,
    };
    let before_end = match end {
        Bound::Included(value) => first <= value.as_slice(),
        Bound::Excluded(value) => first < value.as_slice(),
        Bound::Unbounded => true,
    };
    after_start && before_end
}

pub(crate) struct SegmentFileInfo {
    pub len: u64,
    pub checksum: u32,
    pub indexes: Vec<PublishedIndexPages>,
    pub typed_locator: TypedLocatorLeaf,
    pub typed_segments: Vec<TypedSegmentFileDescriptor>,
}

pub(crate) struct PublishedIndexPages {
    pub schema: String,
    pub name: String,
    pub unique: bool,
    pub pages: Vec<IndexPageDescriptor>,
}

fn pack_typed_location(segment: usize, row: usize) -> OQLResult<u32> {
    let segment = u16::try_from(segment)
        .map_err(|_| OQLError::storage_error("typed segment index exceeds u16", None))?;
    let row = u16::try_from(row)
        .map_err(|_| OQLError::storage_error("typed segment row exceeds u16", None))?;
    ((u32::from(segment) << 16) | u32::from(row))
        .checked_add(1)
        .ok_or_else(|| OQLError::storage_error("typed locator uses its reserved sentinel", None))
}

fn unpack_typed_location(packed: u64) -> Option<(usize, usize)> {
    let packed = packed.checked_sub(1)?;
    if packed <= u64::from(u32::MAX) {
        Some((
            ((packed as u32) >> 16) as usize,
            ((packed as u32) & 0xffff) as usize,
        ))
    } else {
        Some(((packed >> 32) as usize, (packed as u32) as usize))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct LocatorSortEntry {
    collection_id: u16,
    object_id: u32,
    packed: u32,
}

struct LocatorRunReader {
    file: Box<dyn FileHandle>,
    remaining: usize,
    /// Entries read from the file and not yet given.
    buffer: Vec<u8>,
    position: usize,
}

impl LocatorRunReader {
    fn open(filesystem: &dyn FileSystem, path: &Path) -> OQLResult<Self> {
        let len = usize::try_from(filesystem.file_size(path).map_err(|error| {
            OQLError::storage_error(&format!("inspect locator run: {error}"), None)
        })?)
        .map_err(|_| OQLError::storage_error("locator run is too large", None))?;
        if len % LOCATOR_RUN_ENTRY_LEN != 0 {
            return Err(OQLError::storage_error(
                "locator run has a truncated entry",
                None,
            ));
        }
        let file = filesystem.open(path).map_err(|error| {
            OQLError::storage_error(&format!("open locator run: {error}"), None)
        })?;
        Ok(Self {
            file,
            remaining: len / LOCATOR_RUN_ENTRY_LEN,
            buffer: Vec::new(),
            position: 0,
        })
    }

    fn next(&mut self) -> OQLResult<Option<LocatorSortEntry>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        // Entries are read many at a time: one read for each was most of
        // what building a locator cost.
        if self.position == self.buffer.len() {
            const ENTRIES_A_READ: usize = 8_192;
            let entries = self.remaining.min(ENTRIES_A_READ);
            self.buffer = read_exact_handle(self.file.as_mut(), entries * LOCATOR_RUN_ENTRY_LEN)?;
            self.position = 0;
        }
        let bytes = &self.buffer[self.position..self.position + LOCATOR_RUN_ENTRY_LEN];
        self.position += LOCATOR_RUN_ENTRY_LEN;
        self.remaining -= 1;
        Ok(Some(LocatorSortEntry {
            collection_id: get_u16(bytes, 0)?,
            object_id: get_u32(bytes, 2)?,
            packed: get_u32(bytes, 6)?,
        }))
    }
}

struct LocatorRunWriter {
    file: Box<dyn FileHandle>,
    buffer: Vec<u8>,
}

struct LocatorRunCleanup<'a> {
    filesystem: &'a dyn FileSystem,
    paths: Vec<PathBuf>,
}

impl Drop for LocatorRunCleanup<'_> {
    fn drop(&mut self) {
        for path in &self.paths {
            if self.filesystem.exists(path) {
                let _ = self.filesystem.remove(path);
            }
        }
    }
}

impl LocatorRunWriter {
    fn create(filesystem: &dyn FileSystem, path: &Path) -> OQLResult<Self> {
        let file = filesystem.create(path).map_err(|error| {
            OQLError::storage_error(&format!("create locator run: {error}"), None)
        })?;
        Ok(Self {
            file,
            buffer: Vec::with_capacity(LOCATOR_RUN_WRITE_BUFFER),
        })
    }

    fn push(&mut self, entry: LocatorSortEntry) -> OQLResult<()> {
        self.buffer
            .extend_from_slice(&entry.collection_id.to_le_bytes());
        self.buffer
            .extend_from_slice(&entry.object_id.to_le_bytes());
        self.buffer.extend_from_slice(&entry.packed.to_le_bytes());
        if self.buffer.len() >= LOCATOR_RUN_WRITE_BUFFER {
            self.flush()?;
        }
        Ok(())
    }

    fn flush(&mut self) -> OQLResult<()> {
        if !self.buffer.is_empty() {
            write_all_handle(self.file.as_mut(), &self.buffer)?;
            self.buffer.clear();
        }
        Ok(())
    }

    fn finish(mut self) -> OQLResult<()> {
        self.flush()?;
        self.file
            .sync()
            .map_err(|error| OQLError::storage_error(&format!("sync locator run: {error}"), None))
    }
}

fn locator_temp_path(path: &Path, sequence: u64, kind: &str, ordinal: usize) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(format!(".locator-{sequence}-{kind}-{ordinal}"));
    PathBuf::from(name)
}

fn locator_journal_path(path: &Path) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(".locator-journal");
    PathBuf::from(name)
}

fn write_locator_build_journal(
    filesystem: &dyn FileSystem,
    path: &Path,
    sequence: u64,
    initial_runs: usize,
) -> OQLResult<()> {
    if initial_runs > MAX_LOCATOR_BUILD_RUNS {
        return Err(OQLError::storage_error(
            "typed locator build has too many sort runs",
            None,
        ));
    }
    let mut bytes = [0u8; LOCATOR_BUILD_JOURNAL_LEN];
    bytes[0..4].copy_from_slice(&LOCATOR_BUILD_JOURNAL_MAGIC);
    put_u16(&mut bytes, 4, LOCATOR_BUILD_JOURNAL_VERSION);
    put_u16(&mut bytes, 6, LOCATOR_BUILD_JOURNAL_LEN as u16);
    put_u64(&mut bytes, 8, sequence);
    put_u64(&mut bytes, 16, initial_runs as u64);
    let checksum = crc32fast::hash(&bytes[..28]);
    put_u32(&mut bytes, 28, checksum);
    let journal = locator_journal_path(path);
    let mut file = filesystem.create(&journal).map_err(|error| {
        OQLError::storage_error(&format!("create locator build journal: {error}"), None)
    })?;
    write_all_handle(file.as_mut(), &bytes)?;
    file.sync().map_err(|error| {
        OQLError::storage_error(&format!("sync locator build journal: {error}"), None)
    })?;
    filesystem.sync_all().map_err(|error| {
        OQLError::storage_error(
            &format!("sync locator build journal directory: {error}"),
            None,
        )
    })
}

pub(crate) fn cleanup_typed_locator_spools(
    filesystem: &dyn FileSystem,
    path: &Path,
) -> OQLResult<()> {
    let journal = locator_journal_path(path);
    if !filesystem.exists(&journal) {
        return Ok(());
    }
    let len = usize::try_from(filesystem.file_size(&journal).map_err(|error| {
        OQLError::storage_error(&format!("inspect locator build journal: {error}"), None)
    })?)
    .map_err(|_| OQLError::storage_error("locator build journal is too large", None))?;
    if len < LOCATOR_BUILD_JOURNAL_LEN {
        // The build died while writing its journal. The journal is made
        // durable before the first run is written, so a journal that is
        // not all there has no runs to name: it is all that was left.
        filesystem.remove(&journal).map_err(|error| {
            OQLError::storage_error(&format!("remove locator build journal: {error}"), None)
        })?;
        return filesystem.sync_all().map_err(|error| {
            OQLError::storage_error(
                &format!("sync reclaimed locator build artifacts: {error}"),
                None,
            )
        });
    }
    if len != LOCATOR_BUILD_JOURNAL_LEN {
        return Err(OQLError::storage_error(
            "locator build journal has an invalid length",
            None,
        ));
    }
    let mut file = filesystem.open(&journal).map_err(|error| {
        OQLError::storage_error(&format!("open locator build journal: {error}"), None)
    })?;
    let bytes = read_exact_handle(file.as_mut(), len)?;
    if bytes[0..4] != LOCATOR_BUILD_JOURNAL_MAGIC
        || get_u16(&bytes, 4)? != LOCATOR_BUILD_JOURNAL_VERSION
        || get_u16(&bytes, 6)? as usize != LOCATOR_BUILD_JOURNAL_LEN
        || crc32fast::hash(&bytes[..28]) != get_u32(&bytes, 28)?
    {
        return Err(OQLError::storage_error(
            "locator build journal header or checksum is invalid",
            None,
        ));
    }
    let sequence = get_u64(&bytes, 8)?;
    let initial_runs = usize::try_from(get_u64(&bytes, 16)?)
        .map_err(|_| OQLError::storage_error("locator build run count is too large", None))?;
    if initial_runs > MAX_LOCATOR_BUILD_RUNS {
        return Err(OQLError::storage_error(
            "locator build run count exceeds the recovery limit",
            None,
        ));
    }
    for ordinal in 0..initial_runs {
        let run = locator_temp_path(path, sequence, "run", ordinal);
        if filesystem.exists(&run) {
            filesystem.remove(&run).map_err(|error| {
                OQLError::storage_error(&format!("remove locator build run: {error}"), None)
            })?;
        }
    }
    let mut pass = 0usize;
    let mut pass_inputs = initial_runs;
    while pass_inputs > 1 {
        let outputs = pass_inputs.div_ceil(LOCATOR_SORT_MERGE_FAN_IN);
        for group in 0..outputs {
            let run = locator_temp_path(path, sequence, &format!("merge-{pass}"), group);
            if filesystem.exists(&run) {
                filesystem.remove(&run).map_err(|error| {
                    OQLError::storage_error(&format!("remove locator merge run: {error}"), None)
                })?;
            }
        }
        pass_inputs = outputs;
        pass += 1;
    }
    let pages = locator_temp_path(path, sequence, "pages", 0);
    if filesystem.exists(&pages) {
        filesystem.remove(&pages).map_err(|error| {
            OQLError::storage_error(&format!("remove locator page spool: {error}"), None)
        })?;
    }
    filesystem.remove(&journal).map_err(|error| {
        OQLError::storage_error(&format!("remove locator build journal: {error}"), None)
    })?;
    filesystem.sync_all().map_err(|error| {
        OQLError::storage_error(
            &format!("sync reclaimed locator build artifacts: {error}"),
            None,
        )
    })
}

fn write_locator_run(
    filesystem: &dyn FileSystem,
    path: &Path,
    entries: &mut Vec<LocatorSortEntry>,
) -> OQLResult<()> {
    entries.sort_unstable();
    let mut writer = LocatorRunWriter::create(filesystem, path)?;
    for entry in entries.drain(..) {
        writer.push(entry)?;
    }
    writer.finish()
}

fn merge_locator_runs(
    filesystem: &dyn FileSystem,
    inputs: &[PathBuf],
    output: &Path,
) -> OQLResult<()> {
    let mut readers = inputs
        .iter()
        .map(|path| LocatorRunReader::open(filesystem, path))
        .collect::<OQLResult<Vec<_>>>()?;
    let mut heap = BinaryHeap::<Reverse<(LocatorSortEntry, usize)>>::new();
    for (index, reader) in readers.iter_mut().enumerate() {
        if let Some(entry) = reader.next()? {
            heap.push(Reverse((entry, index)));
        }
    }
    let mut writer = LocatorRunWriter::create(filesystem, output)?;
    while let Some(Reverse((entry, index))) = heap.pop() {
        writer.push(entry)?;
        if let Some(next) = readers[index].next()? {
            heap.push(Reverse((next, index)));
        }
    }
    writer.finish()
}

fn consolidate_locator_runs(
    filesystem: &dyn FileSystem,
    path: &Path,
    sequence: u64,
    mut runs: Vec<PathBuf>,
) -> OQLResult<PathBuf> {
    let mut pass = 0usize;
    while runs.len() > 1 {
        let mut outputs =
            Vec::<PathBuf>::with_capacity(runs.len().div_ceil(LOCATOR_SORT_MERGE_FAN_IN));
        for (group, inputs) in runs.chunks(LOCATOR_SORT_MERGE_FAN_IN).enumerate() {
            let output = locator_temp_path(path, sequence, &format!("merge-{pass}"), group);
            if let Err(error) = merge_locator_runs(filesystem, inputs, &output) {
                let _ = filesystem.remove(&output);
                for completed in &outputs {
                    let _ = filesystem.remove(completed);
                }
                for input in &runs {
                    if filesystem.exists(input) {
                        let _ = filesystem.remove(input);
                    }
                }
                return Err(error);
            }
            outputs.push(output);
        }
        for input in &runs {
            if let Err(error) = filesystem.remove(input) {
                for output in &outputs {
                    let _ = filesystem.remove(output);
                }
                return Err(OQLError::storage_error(
                    &format!("remove locator run: {error}"),
                    None,
                ));
            }
        }
        runs = outputs;
        pass += 1;
    }
    runs.pop()
        .ok_or_else(|| OQLError::storage_error("locator sort produced no run", None))
}

struct PreparedTypedLocator<'a> {
    filesystem: &'a dyn FileSystem,
    root: Vec<u8>,
    pages_path: PathBuf,
    journal_path: PathBuf,
    pages_len: usize,
    fences: Vec<u8>,
}

impl PreparedTypedLocator<'_> {
    fn len(&self) -> usize {
        self.root.len() + self.pages_len + self.fences.len()
    }

    fn write_to(
        &self,
        output: &mut dyn FileHandle,
        checksum: &mut crc32fast::Hasher,
    ) -> OQLResult<()> {
        write_all_handle(output, &self.root)?;
        checksum.update(&self.root);
        let mut pages = self.filesystem.open(&self.pages_path).map_err(|error| {
            OQLError::storage_error(&format!("open locator page spool: {error}"), None)
        })?;
        let mut remaining = self.pages_len;
        let buffer = vec![0u8; 64 * 1024];
        while remaining > 0 {
            let wanted = remaining.min(buffer.len());
            let bytes = read_exact_handle(pages.as_mut(), wanted)?;
            write_all_handle(output, &bytes)?;
            checksum.update(&bytes);
            remaining -= wanted;
        }
        write_all_handle(output, &self.fences)?;
        checksum.update(&self.fences);
        Ok(())
    }
}

impl Drop for PreparedTypedLocator<'_> {
    fn drop(&mut self) {
        let _ = self.filesystem.remove(&self.pages_path);
        let _ = self.filesystem.remove(&self.journal_path);
        let _ = self.filesystem.sync_all();
    }
}

#[cfg(test)]
fn encode_typed_locator(segments: &[Arc<[u8]>]) -> OQLResult<Vec<u8>> {
    let mut collections = BTreeMap::<u16, Vec<u32>>::new();
    let mut fences = Vec::<(usize, String, String)>::new();
    for (segment_index, encoded) in segments.iter().enumerate() {
        let segment = TypedSegment::decode(encoded)?;
        if !segment.authoritative {
            continue;
        }
        if let (Some(first), Some(last)) =
            (segment.document_ids.first(), segment.document_ids.last())
        {
            fences.push((segment_index, first.clone(), last.clone()));
        }
        let slots = collections.entry(segment.collection_id).or_default();
        for (row, object_ref) in segment.object_refs.iter().copied().enumerate() {
            let object_id = object_ref.object_id() as usize;
            if slots.len() <= object_id {
                slots.resize(object_id + 1, 0);
            }
            if slots[object_id] != 0 {
                return Err(OQLError::storage_error(
                    "typed locator contains a duplicate object reference",
                    None,
                ));
            }
            slots[object_id] = pack_typed_location(segment_index, row)?;
        }
    }
    let directory_len = collections
        .len()
        .checked_mul(LOCATOR_DIRECTORY_LEN_V4)
        .ok_or_else(|| OQLError::storage_error("typed locator directory overflow", None))?;
    let slot_count = collections.values().try_fold(0usize, |total, slots| {
        total
            .checked_add(slots.len())
            .ok_or_else(|| OQLError::storage_error("typed locator slot count overflow", None))
    })?;
    let fences_len = fences.iter().try_fold(0usize, |total, (_, first, last)| {
        total
            .checked_add(16)
            .and_then(|length| length.checked_add(first.len()))
            .and_then(|length| length.checked_add(last.len()))
            .ok_or_else(|| OQLError::storage_error("typed locator fence overflow", None))
    })?;
    let mut page_region = Vec::new();
    let mut directory = vec![0u8; directory_len];
    for (index, (collection_id, slots)) in collections.iter().enumerate() {
        let entry = index * LOCATOR_DIRECTORY_LEN_V4;
        put_u16(&mut directory, entry, *collection_id);
        put_u32(
            &mut directory,
            entry + 4,
            as_u32(slots.len(), "typed locator collection slots")?,
        );
        put_u64(&mut directory, entry + 8, page_region.len() as u64);
        put_u32(
            &mut directory,
            entry + 16,
            as_u32(
                slots.len().div_ceil(LOCATOR_PAGE_SLOTS),
                "typed locator collection pages",
            )?,
        );
        for page in slots.chunks(LOCATOR_PAGE_SLOTS) {
            let header = page_region.len();
            page_region.resize(header + LOCATOR_PAGE_HEADER_LEN, 0);
            put_u16(
                &mut page_region,
                header + 4,
                u16::try_from(page.len()).map_err(|_| {
                    OQLError::storage_error("typed locator page has too many slots", None)
                })?,
            );
            let payload = page_region.len();
            page_region.resize(payload + page.len() * 4, 0);
            for (slot, packed) in page.iter().copied().enumerate() {
                put_u32(&mut page_region, payload + slot * 4, packed);
            }
            let checksum = crc32fast::hash(&page_region[payload..]);
            put_u32(&mut page_region, header, checksum);
        }
    }
    let total_len = LOCATOR_HEADER_LEN
        .checked_add(directory_len)
        .and_then(|length| length.checked_add(page_region.len()))
        .and_then(|length| length.checked_add(fences_len))
        .ok_or_else(|| OQLError::storage_error("typed locator length overflow", None))?;
    let mut encoded = vec![0u8; LOCATOR_HEADER_LEN];
    encoded[0..4].copy_from_slice(&LOCATOR_MAGIC);
    put_u16(&mut encoded, 4, LOCATOR_VERSION);
    put_u16(&mut encoded, 6, LOCATOR_HEADER_LEN as u16);
    put_u32(
        &mut encoded,
        8,
        as_u32(collections.len(), "typed locator collections")?,
    );
    let live_count = collections
        .values()
        .map(|slots| slots.iter().filter(|packed| **packed != 0).count())
        .sum::<usize>();
    put_u32(
        &mut encoded,
        12,
        as_u32(live_count, "typed locator live rows")?,
    );
    put_u64(&mut encoded, 16, slot_count as u64);
    put_u32(
        &mut encoded,
        28,
        as_u32(fences.len(), "typed locator fences")?,
    );
    put_u64(&mut encoded, 32, page_region.len() as u64);
    encoded.extend_from_slice(&directory);
    encoded.extend_from_slice(&page_region);
    for (segment_index, first, last) in fences {
        let fence_offset = encoded.len();
        encoded.resize(fence_offset + 16, 0);
        put_u32(
            &mut encoded,
            fence_offset,
            as_u32(segment_index, "typed locator fence segment")?,
        );
        put_u32(
            &mut encoded,
            fence_offset + 4,
            as_u32(first.len(), "typed locator first fence")?,
        );
        put_u32(
            &mut encoded,
            fence_offset + 8,
            as_u32(last.len(), "typed locator last fence")?,
        );
        encoded.extend_from_slice(first.as_bytes());
        encoded.extend_from_slice(last.as_bytes());
    }
    debug_assert_eq!(encoded.len(), total_len);
    let mut root_checksum = crc32fast::Hasher::new();
    root_checksum.update(&encoded[LOCATOR_HEADER_LEN..LOCATOR_HEADER_LEN + directory_len]);
    root_checksum.update(&encoded[LOCATOR_HEADER_LEN + directory_len + page_region.len()..]);
    let checksum = root_checksum.finalize();
    put_u32(&mut encoded, 24, checksum);
    Ok(encoded)
}

fn prepare_typed_locator<'a>(
    filesystem: &'a dyn FileSystem,
    path: &Path,
    sequence: u64,
    segments: &ImageSegments<'_>,
) -> OQLResult<PreparedTypedLocator<'a>> {
    let mut collection_slots = BTreeMap::<u16, usize>::new();
    let mut fences = Vec::<(usize, String, String)>::new();
    let mut live_count = 0usize;
    // Only the part of a segment that names its rows is read, once, and
    // kept for the second pass: a segment carried over from the checkpoint
    // being replaced has no column of it read here at all.
    let mut identities = Vec::with_capacity(segments.len());
    for segment_index in 0..segments.len() {
        let descriptor = segments.descriptor(segment_index)?;
        if !descriptor.authoritative {
            identities.push(None);
            continue;
        }
        let identity = segments.identity(segment_index)?;
        let rows = descriptor.row_count;
        if rows > 0 {
            fences.push((
                segment_index,
                identity.document_id(0)?.to_string(),
                identity.document_id(rows - 1)?.to_string(),
            ));
        }
        for row in 0..rows {
            let object_ref = identity.object_ref(row)?;
            let slots = collection_slots.entry(descriptor.collection_id).or_default();
            *slots = (*slots).max(object_ref.object_id() as usize + 1);
            live_count = live_count
                .checked_add(1)
                .ok_or_else(|| OQLError::storage_error("typed locator live rows overflow", None))?;
        }
        identities.push(Some(identity));
    }
    let initial_run_count = live_count.div_ceil(LOCATOR_SORT_CHUNK_ENTRIES);
    write_locator_build_journal(filesystem, path, sequence, initial_run_count)?;
    let journal_path = locator_journal_path(path);
    let pages_path = locator_temp_path(path, sequence, "pages", 0);
    let mut run_cleanup = LocatorRunCleanup {
        filesystem,
        paths: vec![journal_path.clone(), pages_path.clone()],
    };
    let mut chunk = Vec::<LocatorSortEntry>::with_capacity(LOCATOR_SORT_CHUNK_ENTRIES);
    let mut runs = Vec::<PathBuf>::with_capacity(initial_run_count);
    for (segment_index, identity) in identities.iter().enumerate() {
        let Some(identity) = identity else {
            continue;
        };
        for row in 0..identity.descriptor.row_count {
            let object_ref = identity.object_ref(row)?;
            chunk.push(LocatorSortEntry {
                collection_id: identity.descriptor.collection_id,
                object_id: object_ref.object_id(),
                packed: pack_typed_location(segment_index, row)?,
            });
            if chunk.len() == LOCATOR_SORT_CHUNK_ENTRIES {
                let run = locator_temp_path(path, sequence, "run", runs.len());
                if let Err(error) = write_locator_run(filesystem, &run, &mut chunk) {
                    for previous in &runs {
                        let _ = filesystem.remove(previous);
                    }
                    let _ = filesystem.remove(&run);
                    return Err(error);
                }
                run_cleanup.paths.push(run.clone());
                runs.push(run);
            }
        }
    }
    if !chunk.is_empty() {
        let run = locator_temp_path(path, sequence, "run", runs.len());
        if let Err(error) = write_locator_run(filesystem, &run, &mut chunk) {
            for previous in &runs {
                let _ = filesystem.remove(previous);
            }
            let _ = filesystem.remove(&run);
            return Err(error);
        }
        run_cleanup.paths.push(run.clone());
        runs.push(run);
    }
    debug_assert_eq!(initial_run_count, runs.len());
    let final_run = if runs.is_empty() {
        None
    } else {
        match consolidate_locator_runs(filesystem, path, sequence, runs.clone()) {
            Ok(run) => {
                run_cleanup.paths.push(run.clone());
                Some(run)
            }
            Err(error) => {
                for run in runs {
                    if filesystem.exists(&run) {
                        let _ = filesystem.remove(&run);
                    }
                }
                return Err(error);
            }
        }
    };

    let directory_len = collection_slots
        .len()
        .checked_mul(LOCATOR_DIRECTORY_LEN_V4)
        .ok_or_else(|| OQLError::storage_error("typed locator directory overflow", None))?;
    let mut directory = vec![0u8; directory_len];
    let build_pages = (|| -> OQLResult<usize> {
        let mut writer = filesystem.create(&pages_path).map_err(|error| {
            OQLError::storage_error(&format!("create locator page spool: {error}"), None)
        })?;
        let mut reader = final_run
            .as_ref()
            .map(|run| LocatorRunReader::open(filesystem, run))
            .transpose()?;
        let mut next = reader
            .as_mut()
            .map(LocatorRunReader::next)
            .transpose()?
            .flatten();
        let mut last_key = None::<(u16, u32)>;
        let mut pages_len = 0usize;
        for (index, (collection_id, slots)) in collection_slots.iter().enumerate() {
            let entry = index * LOCATOR_DIRECTORY_LEN_V4;
            put_u16(&mut directory, entry, *collection_id);
            put_u32(
                &mut directory,
                entry + 4,
                as_u32(*slots, "typed locator collection slots")?,
            );
            put_u64(&mut directory, entry + 8, pages_len as u64);
            put_u32(
                &mut directory,
                entry + 16,
                as_u32(
                    slots.div_ceil(LOCATOR_PAGE_SLOTS),
                    "typed locator collection pages",
                )?,
            );
            for page_index in 0..slots.div_ceil(LOCATOR_PAGE_SLOTS) {
                let first_object = page_index * LOCATOR_PAGE_SLOTS;
                let page_slots = LOCATOR_PAGE_SLOTS.min(slots - first_object);
                let mut page = vec![0u8; page_slots * 4];
                while next.is_some_and(|candidate| {
                    candidate.collection_id == *collection_id
                        && (candidate.object_id as usize) < first_object + page_slots
                }) {
                    let candidate = next.take().expect("locator candidate exists");
                    if (candidate.object_id as usize) < first_object
                        || last_key == Some((candidate.collection_id, candidate.object_id))
                    {
                        return Err(OQLError::storage_error(
                            "typed locator contains a duplicate or unordered object reference",
                            None,
                        ));
                    }
                    put_u32(
                        &mut page,
                        (candidate.object_id as usize - first_object) * 4,
                        candidate.packed,
                    );
                    last_key = Some((candidate.collection_id, candidate.object_id));
                    next = reader
                        .as_mut()
                        .map(LocatorRunReader::next)
                        .transpose()?
                        .flatten();
                }
                let mut header = [0u8; LOCATOR_PAGE_HEADER_LEN];
                put_u32(&mut header, 0, crc32fast::hash(&page));
                put_u16(
                    &mut header,
                    4,
                    u16::try_from(page_slots).map_err(|_| {
                        OQLError::storage_error("typed locator page has too many slots", None)
                    })?,
                );
                write_all_handle(writer.as_mut(), &header)?;
                write_all_handle(writer.as_mut(), &page)?;
                pages_len = pages_len
                    .checked_add(header.len() + page.len())
                    .ok_or_else(|| {
                        OQLError::storage_error("typed locator page region overflow", None)
                    })?;
            }
        }
        if next.is_some() {
            return Err(OQLError::storage_error(
                "typed locator sort contains an unknown collection",
                None,
            ));
        }
        writer.sync().map_err(|error| {
            OQLError::storage_error(&format!("sync locator page spool: {error}"), None)
        })?;
        Ok(pages_len)
    })();
    if let Some(run) = &final_run {
        let _ = filesystem.remove(run);
    }
    let pages_len = match build_pages {
        Ok(length) => length,
        Err(error) => {
            let _ = filesystem.remove(&pages_path);
            return Err(error);
        }
    };

    let mut fence_bytes = Vec::new();
    for (segment_index, first, last) in &fences {
        let start = fence_bytes.len();
        fence_bytes.resize(start + 16, 0);
        put_u32(
            &mut fence_bytes,
            start,
            as_u32(*segment_index, "typed locator fence segment")?,
        );
        put_u32(
            &mut fence_bytes,
            start + 4,
            as_u32(first.len(), "typed locator first fence")?,
        );
        put_u32(
            &mut fence_bytes,
            start + 8,
            as_u32(last.len(), "typed locator last fence")?,
        );
        fence_bytes.extend_from_slice(first.as_bytes());
        fence_bytes.extend_from_slice(last.as_bytes());
    }
    let slot_count = collection_slots.values().try_fold(0usize, |total, slots| {
        total
            .checked_add(*slots)
            .ok_or_else(|| OQLError::storage_error("typed locator slot count overflow", None))
    })?;
    let mut root = vec![0u8; LOCATOR_HEADER_LEN];
    root[0..4].copy_from_slice(&LOCATOR_MAGIC);
    put_u16(&mut root, 4, LOCATOR_VERSION);
    put_u16(&mut root, 6, LOCATOR_HEADER_LEN as u16);
    put_u32(
        &mut root,
        8,
        as_u32(collection_slots.len(), "typed locator collections")?,
    );
    put_u32(
        &mut root,
        12,
        as_u32(live_count, "typed locator live rows")?,
    );
    put_u64(&mut root, 16, slot_count as u64);
    put_u32(&mut root, 28, as_u32(fences.len(), "typed locator fences")?);
    put_u64(&mut root, 32, pages_len as u64);
    let mut root_checksum = crc32fast::Hasher::new();
    root_checksum.update(&directory);
    root_checksum.update(&fence_bytes);
    put_u32(&mut root, 24, root_checksum.finalize());
    root.extend_from_slice(&directory);
    tracing::debug!(
        target: "owl_db::storage_engine::checkpoint",
        live_rows = live_count,
        locator_slots = slot_count,
        initial_runs = initial_run_count,
        sort_chunk_entries = LOCATOR_SORT_CHUNK_ENTRIES,
        merge_fan_in = LOCATOR_SORT_MERGE_FAN_IN,
        page_spool_bytes = pages_len,
        "prepared bounded typed locator"
    );
    run_cleanup
        .paths
        .retain(|candidate| candidate != &pages_path && candidate != &journal_path);
    Ok(PreparedTypedLocator {
        filesystem,
        root,
        pages_path,
        journal_path,
        pages_len,
        fences: fence_bytes,
    })
}

fn decode_typed_locator(bytes: Arc<[u8]>) -> OQLResult<TypedLocatorLeaf> {
    if bytes.len() < LOCATOR_HEADER_LEN_LEGACY || bytes[0..4] != LOCATOR_MAGIC {
        return Err(OQLError::storage_error(
            "typed locator header or checksum is invalid",
            None,
        ));
    }
    let version = get_u16(&bytes, 4)?;
    let header_len = if version >= LOCATOR_VERSION {
        LOCATOR_HEADER_LEN
    } else {
        LOCATOR_HEADER_LEN_LEGACY
    };
    if !matches!(
        version,
        LOCATOR_VERSION_V1 | LOCATOR_VERSION_V2 | LOCATOR_VERSION_V3 | LOCATOR_VERSION
    ) || get_u16(&bytes, 6)? as usize != header_len
        || (version < LOCATOR_VERSION
            && crc32fast::hash(&bytes[header_len..]) != get_u32(&bytes, 24)?)
    {
        return Err(OQLError::storage_error(
            "typed locator header or checksum is invalid",
            None,
        ));
    }
    let collection_count = get_u32(&bytes, 8)? as usize;
    let slot_width = if version >= LOCATOR_VERSION_V3 { 4 } else { 8 };
    let page_slots = if version >= LOCATOR_VERSION {
        LOCATOR_PAGE_SLOTS
    } else {
        0
    };
    let live = get_u32(&bytes, 12)? as usize;
    let slot_count = usize::try_from(get_u64(&bytes, 16)?)
        .map_err(|_| OQLError::storage_error("typed locator slot count overflows", None))?;
    if live > slot_count {
        return Err(OQLError::storage_error(
            "typed locator live count is invalid",
            None,
        ));
    }
    let directory_len = if version >= LOCATOR_VERSION {
        LOCATOR_DIRECTORY_LEN_V4
    } else {
        LOCATOR_DIRECTORY_LEN
    };
    let slots_start = header_len
        .checked_add(
            collection_count
                .checked_mul(directory_len)
                .ok_or_else(|| OQLError::storage_error("typed locator directory overflow", None))?,
        )
        .ok_or_else(|| OQLError::storage_error("typed locator directory overflow", None))?;
    let page_region_len = if version >= LOCATOR_VERSION {
        usize::try_from(get_u64(&bytes, 32)?)
            .map_err(|_| OQLError::storage_error("typed locator page region overflows", None))?
    } else {
        slot_count.checked_mul(slot_width).unwrap_or(usize::MAX)
    };
    let fences_start = slots_start
        .checked_add(page_region_len)
        .ok_or_else(|| OQLError::storage_error("typed locator slot region overflows", None))?;
    if fences_start > bytes.len() || (version == LOCATOR_VERSION_V1 && fences_start != bytes.len())
    {
        return Err(OQLError::storage_error(
            "typed locator length is invalid",
            None,
        ));
    }
    if version >= LOCATOR_VERSION {
        let mut root_checksum = crc32fast::Hasher::new();
        root_checksum.update(&bytes[header_len..slots_start]);
        root_checksum.update(&bytes[fences_start..]);
        if root_checksum.finalize() != get_u32(&bytes, 24)? {
            return Err(OQLError::storage_error(
                "typed locator root checksum is invalid",
                None,
            ));
        }
    }
    let mut collections = HashMap::with_capacity(collection_count);
    let mut previous = None;
    for index in 0..collection_count {
        let entry = header_len + index * directory_len;
        let collection_id = get_u16(&bytes, entry)?;
        let slots = get_u32(&bytes, entry + 4)? as usize;
        let relative = usize::try_from(get_u64(&bytes, entry + 8)?)
            .map_err(|_| OQLError::storage_error("typed locator offset overflows", None))?;
        let byte_offset = if version >= LOCATOR_VERSION {
            let pages = get_u32(&bytes, entry + 16)? as usize;
            if pages != slots.div_ceil(LOCATOR_PAGE_SLOTS) || relative > page_region_len {
                return Err(OQLError::storage_error(
                    "typed locator page directory is invalid",
                    None,
                ));
            }
            slots_start + relative
        } else {
            if relative
                .checked_add(slots)
                .is_none_or(|end| end > slot_count)
            {
                return Err(OQLError::storage_error(
                    "typed locator collection directory is invalid",
                    None,
                ));
            }
            slots_start + relative * slot_width
        };
        if collection_id == 0
            || previous.is_some_and(|value| value >= collection_id)
            || collections
                .insert(collection_id, (byte_offset, slots))
                .is_some()
        {
            return Err(OQLError::storage_error(
                "typed locator collection directory is invalid",
                None,
            ));
        }
        previous = Some(collection_id);
    }
    if version >= LOCATOR_VERSION {
        for (start, slots) in collections.values().copied() {
            for page in 0..slots.div_ceil(LOCATOR_PAGE_SLOTS) {
                let expected_slots = LOCATOR_PAGE_SLOTS.min(slots - page * LOCATOR_PAGE_SLOTS);
                let header = start + page * (LOCATOR_PAGE_HEADER_LEN + LOCATOR_PAGE_SLOTS * 4);
                let payload = header + LOCATOR_PAGE_HEADER_LEN;
                let payload_end = payload
                    .checked_add(expected_slots * 4)
                    .filter(|end| *end <= fences_start)
                    .ok_or_else(|| {
                        OQLError::storage_error("typed locator page is truncated", None)
                    })?;
                if get_u16(&bytes, header + 4)? as usize != expected_slots
                    || crc32fast::hash(&bytes[payload..payload_end]) != get_u32(&bytes, header)?
                {
                    return Err(OQLError::storage_error(
                        "typed locator page checksum is invalid",
                        None,
                    ));
                }
            }
        }
    }
    let fence_count = if version >= LOCATOR_VERSION_V2 {
        get_u32(&bytes, 28)? as usize
    } else {
        0
    };
    let mut fences = Vec::with_capacity(fence_count);
    let mut cursor = fences_start;
    let mut previous_segment = None;
    for _ in 0..fence_count {
        let segment_index = get_u32(&bytes, cursor)? as usize;
        let first_len = get_u32(&bytes, cursor + 4)? as usize;
        let last_len = get_u32(&bytes, cursor + 8)? as usize;
        cursor = cursor
            .checked_add(16)
            .ok_or_else(|| OQLError::storage_error("typed locator fence overflows", None))?;
        let first_end = cursor
            .checked_add(first_len)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| {
                OQLError::storage_error("typed locator first fence is truncated", None)
            })?;
        let last_end = first_end
            .checked_add(last_len)
            .filter(|end| *end <= bytes.len())
            .ok_or_else(|| {
                OQLError::storage_error("typed locator last fence is truncated", None)
            })?;
        let first = std::str::from_utf8(&bytes[cursor..first_end])
            .map_err(|_| OQLError::storage_error("typed locator first fence is not UTF-8", None))?
            .to_owned();
        let last = std::str::from_utf8(&bytes[first_end..last_end])
            .map_err(|_| OQLError::storage_error("typed locator last fence is not UTF-8", None))?
            .to_owned();
        if first.is_empty()
            || first > last
            || previous_segment.is_some_and(|previous| previous >= segment_index)
        {
            return Err(OQLError::storage_error(
                "typed locator fence directory is invalid",
                None,
            ));
        }
        fences.push(TypedLocatorFence {
            segment_index,
            first,
            last,
        });
        previous_segment = Some(segment_index);
        cursor = last_end;
    }
    if cursor != bytes.len() {
        return Err(OQLError::storage_error(
            "typed locator has trailing fence bytes",
            None,
        ));
    }
    Ok(TypedLocatorLeaf {
        collections,
        storage: TypedLocatorStorage::Resident(bytes),
        slot_width,
        page_slots,
        len: live,
        fences,
    })
}

fn open_typed_locator(
    filesystem: &dyn FileSystem,
    path: &Path,
    offset: usize,
    length: usize,
) -> OQLResult<TypedLocatorLeaf> {
    let header_prefix = read_file_range(
        filesystem,
        path,
        offset,
        LOCATOR_HEADER_LEN_LEGACY.min(length),
    )?;
    if header_prefix.len() < LOCATOR_HEADER_LEN_LEGACY || header_prefix[0..4] != LOCATOR_MAGIC {
        return Err(OQLError::storage_error(
            "typed locator header is invalid",
            None,
        ));
    }
    let version = get_u16(&header_prefix, 4)?;
    if version < LOCATOR_VERSION {
        return decode_typed_locator(Arc::from(read_file_range(
            filesystem, path, offset, length,
        )?));
    }
    let header = read_file_range(filesystem, path, offset, LOCATOR_HEADER_LEN)?;
    if version != LOCATOR_VERSION
        || get_u16(&header, 6)? as usize != LOCATOR_HEADER_LEN
        || length < LOCATOR_HEADER_LEN
    {
        return Err(OQLError::storage_error(
            "typed locator header is invalid",
            None,
        ));
    }
    let collection_count = get_u32(&header, 8)? as usize;
    let live = get_u32(&header, 12)? as usize;
    let slot_count = usize::try_from(get_u64(&header, 16)?)
        .map_err(|_| OQLError::storage_error("typed locator slot count overflows", None))?;
    if live > slot_count {
        return Err(OQLError::storage_error(
            "typed locator live count is invalid",
            None,
        ));
    }
    let directory_len = collection_count
        .checked_mul(LOCATOR_DIRECTORY_LEN_V4)
        .ok_or_else(|| OQLError::storage_error("typed locator directory overflow", None))?;
    let page_region_len = usize::try_from(get_u64(&header, 32)?)
        .map_err(|_| OQLError::storage_error("typed locator page region overflows", None))?;
    let pages_start = LOCATOR_HEADER_LEN
        .checked_add(directory_len)
        .ok_or_else(|| OQLError::storage_error("typed locator directory overflow", None))?;
    let fences_start = pages_start
        .checked_add(page_region_len)
        .filter(|start| *start <= length)
        .ok_or_else(|| OQLError::storage_error("typed locator page region is truncated", None))?;
    let directory = read_file_range(filesystem, path, offset + LOCATOR_HEADER_LEN, directory_len)?;
    let fence_bytes = read_file_range(
        filesystem,
        path,
        offset + fences_start,
        length - fences_start,
    )?;
    let mut root_checksum = crc32fast::Hasher::new();
    root_checksum.update(&directory);
    root_checksum.update(&fence_bytes);
    if root_checksum.finalize() != get_u32(&header, 24)? {
        return Err(OQLError::storage_error(
            "typed locator root checksum is invalid",
            None,
        ));
    }

    let mut collections = HashMap::with_capacity(collection_count);
    let mut previous = None;
    let mut described_slots = 0usize;
    for index in 0..collection_count {
        let entry = index * LOCATOR_DIRECTORY_LEN_V4;
        let collection_id = get_u16(&directory, entry)?;
        let slots = get_u32(&directory, entry + 4)? as usize;
        let relative = usize::try_from(get_u64(&directory, entry + 8)?)
            .map_err(|_| OQLError::storage_error("typed locator offset overflows", None))?;
        let pages = get_u32(&directory, entry + 16)? as usize;
        let expected_pages = slots.div_ceil(LOCATOR_PAGE_SLOTS);
        let last_slots = if slots == 0 {
            0
        } else {
            slots - (expected_pages - 1) * LOCATOR_PAGE_SLOTS
        };
        let encoded_len = if expected_pages == 0 {
            0
        } else {
            (expected_pages - 1)
                .checked_mul(LOCATOR_PAGE_HEADER_LEN + LOCATOR_PAGE_SLOTS * 4)
                .and_then(|bytes| bytes.checked_add(LOCATOR_PAGE_HEADER_LEN + last_slots * 4))
                .ok_or_else(|| OQLError::storage_error("typed locator pages overflow", None))?
        };
        if collection_id == 0
            || previous.is_some_and(|value| value >= collection_id)
            || pages != expected_pages
            || relative
                .checked_add(encoded_len)
                .is_none_or(|end| end > page_region_len)
            || collections
                .insert(collection_id, (pages_start + relative, slots))
                .is_some()
        {
            return Err(OQLError::storage_error(
                "typed locator collection directory is invalid",
                None,
            ));
        }
        described_slots = described_slots
            .checked_add(slots)
            .ok_or_else(|| OQLError::storage_error("typed locator slot count overflow", None))?;
        previous = Some(collection_id);
    }
    if described_slots != slot_count {
        return Err(OQLError::storage_error(
            "typed locator slot count conflicts with its directory",
            None,
        ));
    }

    let fence_count = get_u32(&header, 28)? as usize;
    let mut fences = Vec::with_capacity(fence_count);
    let mut cursor = 0usize;
    let mut previous_segment = None;
    for _ in 0..fence_count {
        let segment_index = get_u32(&fence_bytes, cursor)? as usize;
        let first_len = get_u32(&fence_bytes, cursor + 4)? as usize;
        let last_len = get_u32(&fence_bytes, cursor + 8)? as usize;
        cursor = cursor
            .checked_add(16)
            .ok_or_else(|| OQLError::storage_error("typed locator fence overflows", None))?;
        let first_end = cursor
            .checked_add(first_len)
            .filter(|end| *end <= fence_bytes.len())
            .ok_or_else(|| {
                OQLError::storage_error("typed locator first fence is truncated", None)
            })?;
        let last_end = first_end
            .checked_add(last_len)
            .filter(|end| *end <= fence_bytes.len())
            .ok_or_else(|| {
                OQLError::storage_error("typed locator last fence is truncated", None)
            })?;
        let first = std::str::from_utf8(&fence_bytes[cursor..first_end])
            .map_err(|_| OQLError::storage_error("typed locator first fence is not UTF-8", None))?
            .to_owned();
        let last = std::str::from_utf8(&fence_bytes[first_end..last_end])
            .map_err(|_| OQLError::storage_error("typed locator last fence is not UTF-8", None))?
            .to_owned();
        if first.is_empty()
            || first > last
            || previous_segment.is_some_and(|previous| previous >= segment_index)
        {
            return Err(OQLError::storage_error(
                "typed locator fence directory is invalid",
                None,
            ));
        }
        fences.push(TypedLocatorFence {
            segment_index,
            first,
            last,
        });
        previous_segment = Some(segment_index);
        cursor = last_end;
    }
    if cursor != fence_bytes.len() {
        return Err(OQLError::storage_error(
            "typed locator has trailing fence bytes",
            None,
        ));
    }
    let file = filesystem
        .open(path)
        .map(Arc::<dyn FileHandle>::from)
        .map_err(|error| {
            OQLError::storage_error(&format!("open typed locator pages: {error}"), None)
        })?;
    Ok(TypedLocatorLeaf {
        collections,
        storage: TypedLocatorStorage::File {
            file,
            base_offset: offset,
            cache: Arc::new(Mutex::new(LocatorPageCache::default())),
        },
        slot_width: 4,
        page_slots: LOCATOR_PAGE_SLOTS,
        len: live,
        fences,
    })
}

pub(crate) fn write_segment_file(
    filesystem: &dyn FileSystem,
    path: &Path,
    image: &CheckpointImage,
    max_size_bytes: usize,
) -> OQLResult<SegmentFileInfo> {
    let metadata = bincode::serialize(&image.metadata).map_err(|error| {
        OQLError::serialization_error(&format!("cannot encode checkpoint metadata: {error}"), None)
    })?;
    let mut records = image
        .records
        .iter()
        .map(|(object_ref, record)| (*object_ref, ImageRecord::Held(record)))
        .collect::<Vec<_>>();
    if let Some(spool) = &image.record_spool {
        records.extend(spool.entries.iter().map(|(object_ref, offset, length, checksum)| {
            (
                *object_ref,
                ImageRecord::Spooled {
                    offset: *offset,
                    length: *length,
                    checksum: *checksum,
                },
            )
        }));
        records.extend(spool.carried.iter().map(|(object_ref, offset, length, checksum)| {
            (
                *object_ref,
                ImageRecord::Carried {
                    offset: *offset,
                    length: *length,
                    checksum: *checksum,
                },
            )
        }));
    }
    records.sort_by_key(|(object_ref, _)| object_ref.packed());
    let records_len = records.iter().try_fold(0usize, |total, (_, record)| {
        total
            .checked_add(record.len())
            .ok_or_else(|| OQLError::storage_error("checkpoint record region overflow", None))
    })?;
    let directory_len = records
        .len()
        .checked_mul(DIRECTORY_ENTRY_LEN)
        .ok_or_else(|| OQLError::storage_error("checkpoint directory overflow", None))?;
    let mut ordered_indexes = image.indexes.iter().collect::<Vec<_>>();
    ordered_indexes
        .sort_by(|left, right| (&left.schema, &left.name).cmp(&(&right.schema, &right.name)));
    let mut index_pages = Vec::new();
    let mut indexes_len = 0usize;
    for index in ordered_indexes {
        if let Some(spooled) = &index.spooled {
            let last_page = spooled.pages.len().saturating_sub(1);
            for (page, described) in spooled.pages.iter().enumerate() {
                indexes_len = indexes_len.checked_add(described.len).ok_or_else(|| {
                    OQLError::storage_error("checkpoint index region overflow", None)
                })?;
                index_pages.push((index, page..page, page == 0, page == last_page));
            }
            continue;
        }
        let ranges = plan_index_pages(index)?;
        let last_page = ranges.len() - 1;
        for (page, range) in ranges.into_iter().enumerate() {
            indexes_len = indexes_len
                .checked_add(encoded_index_page_len(index, range.clone())?)
                .ok_or_else(|| OQLError::storage_error("checkpoint index region overflow", None))?;
            index_pages.push((index, range, page == 0, page == last_page));
        }
    }
    let segments = ImageSegments::of(image);
    let segment_descriptors = (0..segments.len())
        .map(|number| segments.descriptor(number))
        .collect::<OQLResult<Vec<_>>>()?;
    let typed_segments_len = segment_descriptors
        .iter()
        .try_fold(0usize, |total, descriptor| total.checked_add(descriptor.encoded_len))
        .ok_or_else(|| OQLError::storage_error("typed segment region overflow", None))?;
    let typed_locator = prepare_typed_locator(filesystem, path, image.sequence, &segments)?;
    let total_len = SEGMENT_HEADER_LEN
        .checked_add(metadata.len())
        .and_then(|length| length.checked_add(directory_len))
        .and_then(|length| length.checked_add(records_len))
        .and_then(|length| length.checked_add(indexes_len))
        .and_then(|length| length.checked_add(typed_locator.len()))
        .and_then(|length| length.checked_add(typed_segments_len))
        .ok_or_else(|| OQLError::storage_error("checkpoint segment length overflow", None))?;
    let typed_segments_start = total_len - typed_segments_len;
    let mut typed_offset = typed_segments_start;
    let typed_segment_descriptors = segment_descriptors
        .iter()
        .map(|descriptor| {
            let descriptor = *descriptor;
            let location = TypedSegmentFileDescriptor {
                offset: typed_offset,
                descriptor,
            };
            typed_offset = typed_offset
                .checked_add(descriptor.encoded_len)
                .ok_or_else(|| {
                    OQLError::storage_error("typed segment descriptor offset overflow", None)
                })?;
            Ok(location)
        })
        .collect::<OQLResult<Vec<_>>>()?;
    if typed_offset != total_len {
        return Err(OQLError::storage_error(
            "typed segment descriptors do not cover their output region",
            None,
        ));
    }
    if max_size_bytes > 0 && total_len > max_size_bytes {
        return Err(OQLError::storage_error(
            "checkpoint exceeds configured storage size limit",
            None,
        ));
    }
    let mut header = [0; SEGMENT_HEADER_LEN];
    header[0..4].copy_from_slice(&SEGMENT_MAGIC);
    put_u16(&mut header, 4, SEGMENT_VERSION);
    put_u16(&mut header, 6, SEGMENT_HEADER_LEN as u16);
    put_u64(&mut header, 8, image.sequence);
    put_u64(&mut header, 16, image.checkpoint_lsn);
    put_u32(
        &mut header,
        24,
        as_u32(metadata.len(), "checkpoint metadata")?,
    );
    put_u32(
        &mut header,
        28,
        as_u32(records.len(), "checkpoint object count")?,
    );
    put_u32(
        &mut header,
        32,
        as_u32(directory_len, "checkpoint directory")?,
    );
    put_u32(
        &mut header,
        36,
        as_u32(index_pages.len(), "checkpoint index page count")?,
    );
    put_u64(&mut header, 40, records_len as u64);
    put_u64(&mut header, 48, total_len as u64);
    put_u64(&mut header, 60, typed_segments_len as u64);
    put_u64(&mut header, 72, typed_locator.len() as u64);

    let mut directory = vec![0; directory_len];
    let mut record_offset = 0usize;
    for (index, (object_ref, record)) in records.iter().enumerate() {
        let entry = index * DIRECTORY_ENTRY_LEN;
        put_u64(&mut directory, entry, object_ref.packed());
        put_u64(&mut directory, entry + 8, record_offset as u64);
        put_u32(
            &mut directory,
            entry + 16,
            as_u32(record.len(), "object record")?,
        );
        put_u32(&mut directory, entry + 20, record.checksum());
        record_offset += record.len();
    }
    let root_checksum = checkpoint_root_checksum(&header, &[&metadata, &directory]);
    put_u32(&mut header, 68, root_checksum);

    // The checkpoint's bytes go to a part of their own, and the file at
    // the checkpoint's path becomes a root that says where they are. Each
    // region is an extent of its own, and so is each column segment.
    let mut file = Box::new(
        super::parts::PartWriter::create(filesystem, path, image.sequence).map_err(|error| {
            OQLError::storage_error(&format!("create checkpoint part: {error}"), None)
        })?,
    );
    let mut internal = crc32fast::Hasher::new();
    for bytes in [&header[..], &metadata, &directory] {
        write_all_handle(file.as_mut(), bytes)?;
        internal.update(bytes);
        file.cut();
    }
    // What is carried over from the checkpoint being replaced is listed
    // from the parts that hold it there, and not written again. A part of
    // which less than half would still be listed is not listed from at
    // all: what is wanted of it is copied, so that the part can go, and
    // what is not wanted of it does not stay on disk for good.
    let base_path = image
        .record_spool
        .as_ref()
        .and_then(|spool| spool.base.clone())
        .or_else(|| image.segment_spool.as_ref().and_then(|spool| spool.base.clone()));
    let base = match &base_path {
        Some(base_path) => super::parts::root_tables(filesystem, base_path).map_err(|error| {
            OQLError::storage_error(&format!("read the root of the checkpoint being replaced: {error}"), None)
        })?,
        None => None,
    };
    let listed_from = {
        let mut wanted = HashMap::<u64, u64>::new();
        if let Some(base) = &base {
            for (_, record) in &records {
                if let ImageRecord::Carried { offset, length, .. } = record {
                    if let Some((part, _, _)) = base.place(*offset, *length as u64) {
                        *wanted.entry(part).or_default() += *length as u64;
                    }
                }
            }
            for number in 0..segments.len() {
                if let Some(offset) = segments.carried(number) {
                    let length = segment_descriptors[number].encoded_len as u64;
                    if let Some((part, _, _)) = base.place(offset, length) {
                        *wanted.entry(part).or_default() += length;
                    }
                }
            }
            for (index, range, _, _) in &index_pages {
                let carried = index
                    .spooled
                    .as_ref()
                    .map(|spooled| &spooled.pages[range.start])
                    .filter(|page| page.carried);
                if let Some(page) = carried {
                    if let Some((part, _, _)) = base.place(page.offset, page.len as u64) {
                        *wanted.entry(part).or_default() += page.len as u64;
                    }
                }
            }
        }
        wanted
            .into_iter()
            .filter(|(part, bytes)| {
                base.as_ref()
                    .and_then(|base| base.part_len(*part))
                    .is_some_and(|part_len| bytes.saturating_mul(2) >= part_len)
            })
            .map(|(part, _)| part)
            .collect::<HashSet<u64>>()
    };
    let placed = |offset: u64, length: u64| {
        base.as_ref()
            .and_then(|base| base.place(offset, length))
            .filter(|(part, _, _)| listed_from.contains(part))
    };
    let from_base = |offset: u64, length: usize| -> OQLResult<Vec<u8>> {
        let base_path = base_path
            .as_ref()
            .ok_or_else(|| OQLError::storage_error("carried from no checkpoint", None))?;
        read_file_range(filesystem, base_path, offset as usize, length)
    };
    for (_, record) in records {
        match record {
            ImageRecord::Carried { offset, length, checksum } => {
                match placed(offset, length as u64) {
                    Some((part, part_offset, _)) => {
                        file.list(part, part_offset, length as u64, checksum, true);
                        internal.combine(&crc32fast::Hasher::new_with_initial_len(checksum, length as u64));
                    }
                    None => {
                        let record = from_base(offset, length as usize)?;
                        if crc32fast::hash(&record) != checksum {
                            return Err(OQLError::storage_error(
                                "a carried record does not read back as it was",
                                None,
                            ));
                        }
                        write_all_handle(file.as_mut(), &record)?;
                        internal.update(&record);
                    }
                }
            }
            ImageRecord::Held(record) => {
                write_all_handle(file.as_mut(), record)?;
                internal.update(record);
            }
            ImageRecord::Spooled { offset, length, checksum } => {
                let spool = image.record_spool.as_ref().ok_or_else(|| {
                    OQLError::storage_error("a spooled record has no spool", None)
                })?;
                let record = spool.read(offset, length)?;
                if crc32fast::hash(&record) != checksum {
                    return Err(OQLError::storage_error(
                        "a spooled record does not read back as it was written",
                        None,
                    ));
                }
                write_all_handle(file.as_mut(), &record)?;
                internal.update(&record);
            }
        }
    }
    file.cut();
    let mut published_indexes = Vec::<PublishedIndexPages>::new();
    let mut index_offset = SEGMENT_HEADER_LEN + metadata.len() + directory_len + records_len;
    for (index, range, first, last) in index_pages {
        // A page carried over from the checkpoint being replaced is
        // listed from the part that holds it there; any other is written.
        let carried = index
            .spooled
            .as_ref()
            .map(|spooled| &spooled.pages[range.start])
            .filter(|page| page.carried);
        let listed = match carried {
            Some(page) => placed(page.offset, page.len as u64).map(|place| (page, place)),
            None => None,
        };
        let (first_key, last_key, block_len) = match (listed, &index.spooled) {
            (Some((page, (part, part_offset, whole))), _) => {
                // The checksum of a stretch that is exactly an extent is
                // on record; any other is read to be known.
                let checksum = match whole {
                    Some(checksum) => checksum,
                    None => crc32fast::hash(&from_base(page.offset, page.len)?),
                };
                file.list(part, part_offset, page.len as u64, checksum, false);
                internal.combine(&crc32fast::Hasher::new_with_initial_len(checksum, page.len as u64));
                (page.first_key.clone(), page.last_key.clone(), page.len)
            }
            (None, Some(spooled)) => {
                let described = &spooled.pages[range.start];
                let block = match described.carried {
                    true => from_base(described.offset, described.len)?,
                    false => {
                        let pages = spooled.file.file.as_ref().ok_or_else(|| {
                            OQLError::storage_error("index pages file is closed", None)
                        })?;
                        read_exact_at(pages.as_ref(), described.offset as usize, described.len)?
                    }
                };
                write_all_handle(file.as_mut(), &block)?;
                internal.update(&block);
                file.cut();
                (described.first_key.clone(), described.last_key.clone(), block.len())
            }
            (None, None) => {
                let block = encode_index_page(index, range.clone(), first, last)?;
                write_all_handle(file.as_mut(), &block)?;
                internal.update(&block);
                file.cut();
                (
                    index.entries[range.clone()].first().map(|entry| entry.0.clone()),
                    index.entries[range.clone()].last().map(|entry| entry.0.clone()),
                    block.len(),
                )
            }
        };
        if first {
            published_indexes.push(PublishedIndexPages {
                schema: index.schema.clone(),
                name: index.name.clone(),
                unique: index.unique,
                pages: Vec::new(),
            });
        }
        published_indexes
            .last_mut()
            .ok_or_else(|| OQLError::storage_error("index page has no published chain", None))?
            .pages
            .push(IndexPageDescriptor {
                location: IndexPageLocation {
                    path: path.to_path_buf(),
                    offset: index_offset,
                    len: block_len,
                },
                first_key,
                last_key,
                // A newly published base must read through the durable file
                // at least once so post-publication corruption is not hidden
                // by the writer's in-memory source entries.
                cached_entries: None,
            });
        index_offset += block_len;
    }
    file.cut();
    typed_locator.write_to(file.as_mut(), &mut internal)?;
    file.cut();
    for number in 0..segments.len() {
        if let Some(offset) = segments.carried(number) {
            let length = segment_descriptors[number].encoded_len;
            if let Some((part, part_offset, whole)) = placed(offset, length as u64) {
                // The checksum of a stretch that is exactly an extent is
                // on record; any other is read to be known.
                let checksum = match whole {
                    Some(checksum) => checksum,
                    None => crc32fast::hash(&from_base(offset, length)?),
                };
                file.list(part, part_offset, length as u64, checksum, false);
                internal.combine(&crc32fast::Hasher::new_with_initial_len(checksum, length as u64));
                continue;
            }
        }
        let segment = segments.bytes(number)?;
        if segment.len() != segment_descriptors[number].encoded_len {
            return Err(OQLError::storage_error(
                "a segment does not read back at the length it was written",
                None,
            ));
        }
        write_all_handle(file.as_mut(), &segment)?;
        internal.update(&segment);
        file.cut();
    }
    let internal_checksum = internal.finalize();
    // The header goes in again with the checksum of everything in it.
    put_u32(&mut header, 56, internal_checksum);
    if file.checkpoint_len() != total_len as u64 {
        return Err(OQLError::storage_error(
            "a checkpoint was not written at the length it was planned",
            None,
        ));
    }
    let (part_len, extents) = file.finish(&header).map_err(|error| {
        OQLError::storage_error(&format!("sync checkpoint part: {error}"), None)
    })?;
    // The new part, and each earlier part an extent is listed from.
    let mut part_lens = vec![(image.sequence, part_len)];
    for extent in &extents {
        if part_lens.iter().any(|(part, _)| *part == extent.part) {
            continue;
        }
        let known = base
            .as_ref()
            .and_then(|base| base.part_len(extent.part))
            .ok_or_else(|| OQLError::storage_error("a checkpoint lists a part of unknown length", None))?;
        part_lens.push((extent.part, known));
    }
    // The part is durable before the root that names it is written.
    super::parts::write_root(filesystem, path, total_len as u64, &part_lens, &extents)
    .map_err(|error| OQLError::storage_error(&format!("write checkpoint root: {error}"), None))?;
    filesystem.sync_all().map_err(|error| {
        OQLError::storage_error(&format!("sync checkpoint directory: {error}"), None)
    })?;
    Ok(SegmentFileInfo {
        len: total_len as u64,
        // Format 6 manifests authenticate the same checksum embedded in the
        // segment header. The writer computed it while streaming output, so
        // publication does not reread the complete immutable file.
        checksum: internal_checksum,
        indexes: published_indexes,
        typed_locator: open_typed_locator(
            filesystem,
            path,
            typed_segments_start - typed_locator.len(),
            typed_locator.len(),
        )?,
        typed_segments: typed_segment_descriptors,
    })
}

pub(crate) fn decode_segment_file(
    filesystem: &dyn FileSystem,
    path: &Path,
    expected_len: u64,
    expected_checksum: u32,
    verification: SegmentVerification,
) -> OQLResult<DecodedCheckpoint> {
    let file_len = usize::try_from(expected_len)
        .map_err(|_| OQLError::storage_error("checkpoint segment is too large", None))?;
    if filesystem.file_size(path).map_err(|error| {
        OQLError::storage_error(&format!("inspect checkpoint segment: {error}"), None)
    })? != expected_len
    {
        return Err(OQLError::storage_error(
            "published checkpoint segment length does not match its manifest",
            None,
        ));
    }
    let header_prefix = read_file_range(filesystem, path, 0, 8)?;
    let segment_version = get_u16(&header_prefix, 4)?;
    let header_len = get_u16(&header_prefix, 6)? as usize;
    let expected_header_len = match segment_version {
        2 => SEGMENT_HEADER_LEN_V2,
        SEGMENT_VERSION_V3 | SEGMENT_VERSION_V4 => SEGMENT_HEADER_LEN_V4,
        SEGMENT_VERSION_V5 | SEGMENT_VERSION => SEGMENT_HEADER_LEN,
        _ => 0,
    };
    if header_prefix[0..4] != SEGMENT_MAGIC || header_len != expected_header_len {
        return Err(OQLError::storage_error(
            "published checkpoint segment header conflicts with its manifest",
            None,
        ));
    }
    let header = read_file_range(filesystem, path, 0, header_len)?;
    if header[0..4] != SEGMENT_MAGIC || get_u64(&header, 48)? != expected_len {
        return Err(OQLError::storage_error(
            "published checkpoint segment header conflicts with its manifest",
            None,
        ));
    }
    if verification == SegmentVerification::Audit {
        let (checksum, internal_checksum) = stream_segment_checksums(filesystem, path, file_len)?;
        let manifest_checksum = if segment_version >= SEGMENT_VERSION {
            internal_checksum
        } else {
            checksum
        };
        if manifest_checksum != expected_checksum || internal_checksum != get_u32(&header, 56)? {
            return Err(OQLError::storage_error(
                "published checkpoint segment checksum mismatch",
                None,
            ));
        }
    }
    let metadata_len = get_u32(&header, 24)? as usize;
    let entry_count = get_u32(&header, 28)? as usize;
    let directory_len = get_u32(&header, 32)? as usize;
    let index_count = get_u32(&header, 36)? as usize;
    let typed_segments_len = if segment_version >= 3 {
        usize::try_from(get_u64(&header, 60)?)
            .map_err(|_| OQLError::storage_error("typed segment region is too large", None))?
    } else {
        0
    };
    let typed_locator_len = if segment_version >= SEGMENT_VERSION_V5 {
        usize::try_from(get_u64(&header, 72)?)
            .map_err(|_| OQLError::storage_error("typed locator region is too large", None))?
    } else {
        0
    };
    let records_len = usize::try_from(get_u64(&header, 40)?)
        .map_err(|_| OQLError::storage_error("checkpoint record length overflow", None))?;
    if directory_len
        != entry_count
            .checked_mul(DIRECTORY_ENTRY_LEN)
            .ok_or_else(|| OQLError::storage_error("checkpoint directory length overflow", None))?
    {
        return Err(OQLError::storage_error(
            "checkpoint directory length is invalid",
            None,
        ));
    }
    let metadata_start = header_len;
    let directory_start = metadata_start
        .checked_add(metadata_len)
        .ok_or_else(|| OQLError::storage_error("checkpoint metadata overflow", None))?;
    let records_start = directory_start
        .checked_add(directory_len)
        .ok_or_else(|| OQLError::storage_error("checkpoint directory overflow", None))?;
    let records_end = records_start
        .checked_add(records_len)
        .filter(|end| *end <= file_len)
        .ok_or_else(|| OQLError::storage_error("checkpoint record region is truncated", None))?;
    if typed_segments_len > file_len.saturating_sub(records_end) {
        return Err(OQLError::storage_error(
            "checkpoint typed segment region is truncated",
            None,
        ));
    }
    let typed_segments_start = file_len - typed_segments_len;
    let typed_locator_start = typed_segments_start
        .checked_sub(typed_locator_len)
        .filter(|start| *start >= records_end)
        .ok_or_else(|| {
            OQLError::storage_error("checkpoint typed locator region is truncated", None)
        })?;
    let typed_locator = if typed_locator_len == 0 {
        None
    } else {
        Some(open_typed_locator(
            filesystem,
            path,
            typed_locator_start,
            typed_locator_len,
        )?)
    };
    let typed_segment_descriptors =
        discover_typed_segments(filesystem, path, typed_segments_start, typed_segments_len)?;
    let typed_segments = open_typed_segment_handles(
        filesystem,
        path,
        &typed_segment_descriptors,
        verification == SegmentVerification::Audit,
    )?;
    let mut prefix = read_file_range(
        filesystem,
        path,
        metadata_start,
        metadata_len + directory_len,
    )?;
    if segment_version >= SEGMENT_VERSION_V5
        && checkpoint_root_checksum(&header, &[&prefix]) != get_u32(&header, 68)?
    {
        return Err(OQLError::storage_error(
            "checkpoint root checksum mismatch",
            None,
        ));
    }
    let metadata: CheckpointMetadata =
        bincode::deserialize(&prefix[..metadata_len]).map_err(|error| {
            OQLError::serialization_error(
                &format!("cannot decode checkpoint metadata: {error}"),
                None,
            )
        })?;
    let directory = prefix.split_off(metadata_len);
    Ok(DecodedCheckpoint {
        sequence: get_u64(&header, 8)?,
        checkpoint_lsn: get_u64(&header, 16)?,
        metadata,
        indexes: SegmentIndexReader {
            path: path.to_path_buf(),
            start: records_end,
            len: typed_locator_start - records_end,
            count: index_count,
        },
        records: SegmentRecordReader {
            path: path.to_path_buf(),
            directory,
            entry_count,
            records_start,
            records_len,
        },
        typed_segment_descriptors,
        typed_segments,
        typed_locator,
    })
}

fn discover_typed_segments(
    filesystem: &dyn FileSystem,
    path: &Path,
    start: usize,
    len: usize,
) -> OQLResult<Vec<TypedSegmentFileDescriptor>> {
    let end = start
        .checked_add(len)
        .ok_or_else(|| OQLError::storage_error("typed segment region overflow", None))?;
    let mut descriptors = Vec::new();
    let mut offset = start;
    while offset < end {
        let remaining = end - offset;
        if remaining < TYPED_HEADER_LEN {
            return Err(OQLError::storage_error(
                "typed segment region has a truncated descriptor",
                None,
            ));
        }
        let header = read_file_range(filesystem, path, offset, TYPED_HEADER_LEN)?;
        let descriptor = TypedSegment::descriptor(&header)?;
        let next = offset
            .checked_add(descriptor.encoded_len)
            .filter(|next| *next <= end)
            .ok_or_else(|| {
                OQLError::storage_error("typed segment descriptor exceeds its region", None)
            })?;
        descriptors.push(TypedSegmentFileDescriptor { offset, descriptor });
        offset = next;
    }
    Ok(descriptors)
}

pub(crate) struct BaseSegmentHandle {
    /// The checkpoint this reads the records of.
    path: PathBuf,
    file: Mutex<Box<dyn FileHandle>>,
    /// The reference of the first entry of each block of the directory.
    /// The directory stays in the file: it has an entry for every record,
    /// and held whole it would cost memory for every row.
    fences: Vec<ObjRef>,
    /// Blocks of the directory read lately, and the order they came in.
    blocks: Mutex<(HashMap<usize, Arc<[u8]>>, VecDeque<usize>)>,
    entry_count: usize,
    directory_start: usize,
    records_start: usize,
    records_len: usize,
    /// The stretch of the record region read last, and where it starts.
    /// Records lie in the order of their references, so the rows of one
    /// collection are read one after another, and a stretch read once
    /// serves the records that follow.
    window: Mutex<(usize, Vec<u8>)>,
    /// Where the record read last ended. A record that starts there, or
    /// just past it, is the next of a run, and worth reading ahead for.
    last_end: std::sync::atomic::AtomicUsize,
}

/// How much of the record region one read takes in.
const RECORD_WINDOW: usize = 32 * 1024;

/// How many directory entries are read from the file at a time: 4 KB.
const DIRECTORY_BLOCK: usize = 128;

/// How many directory blocks are kept once read: 1 MB.
const DIRECTORY_BLOCKS_KEPT: usize = 256;

/// Where a record lies in the record region, and its checksum.
#[derive(Clone, Copy)]
struct Located {
    offset: usize,
    length: usize,
    checksum: u32,
}

impl BaseSegmentHandle {
    pub(crate) fn open(
        filesystem: Arc<dyn FileSystem>,
        path: &Path,
        manifest: Manifest,
    ) -> OQLResult<Self> {
        let file_len = usize::try_from(filesystem.file_size(path).map_err(|error| {
            OQLError::storage_error(&format!("inspect base segment: {error}"), None)
        })?)
        .map_err(|_| OQLError::storage_error("base segment is too large to address", None))?;
        let manifest_len = usize::try_from(manifest.segment_len)
            .map_err(|_| OQLError::storage_error("manifest segment length overflow", None))?;
        if file_len != manifest_len || file_len < SEGMENT_HEADER_LEN_V2 {
            return Err(OQLError::storage_error(
                "base segment length conflicts with its manifest",
                None,
            ));
        }
        let header_prefix = read_file_range(filesystem.as_ref(), path, 0, 8)?;
        let version = get_u16(&header_prefix, 4)?;
        let header_len = get_u16(&header_prefix, 6)? as usize;
        let expected_header_len = match version {
            2 => SEGMENT_HEADER_LEN_V2,
            SEGMENT_VERSION_V3 | SEGMENT_VERSION_V4 => SEGMENT_HEADER_LEN_V4,
            SEGMENT_VERSION_V5 | SEGMENT_VERSION => SEGMENT_HEADER_LEN,
            _ => 0,
        };
        if header_prefix[0..4] != SEGMENT_MAGIC || header_len != expected_header_len {
            return Err(OQLError::storage_error(
                "base segment header is invalid",
                None,
            ));
        }
        let header = read_file_range(filesystem.as_ref(), path, 0, header_len)?;
        if get_u64(&header, 48)? as usize != file_len {
            return Err(OQLError::storage_error(
                "base segment header is invalid",
                None,
            ));
        }
        let metadata_len = get_u32(&header, 24)? as usize;
        let entry_count = get_u32(&header, 28)? as usize;
        let directory_len = get_u32(&header, 32)? as usize;
        let records_len = usize::try_from(get_u64(&header, 40)?)
            .map_err(|_| OQLError::storage_error("base record region is too large", None))?;
        if directory_len
            != entry_count
                .checked_mul(DIRECTORY_ENTRY_LEN)
                .ok_or_else(|| {
                    OQLError::storage_error("base segment directory length overflow", None)
                })?
        {
            return Err(OQLError::storage_error(
                "base segment directory length is invalid",
                None,
            ));
        }
        let directory_start = header_len
            .checked_add(metadata_len)
            .ok_or_else(|| OQLError::storage_error("base segment metadata overflow", None))?;
        let records_start = directory_start
            .checked_add(directory_len)
            .filter(|start| *start <= file_len)
            .ok_or_else(|| OQLError::storage_error("base segment directory is truncated", None))?;
        records_start
            .checked_add(records_len)
            .filter(|end| *end <= file_len)
            .ok_or_else(|| OQLError::storage_error("base record region is truncated", None))?;
        // The directory is read through once, a stretch at a time, to
        // check it and to note where each of its blocks begins.
        let mut fences = Vec::with_capacity(entry_count.div_ceil(DIRECTORY_BLOCK));
        let mut previous = None;
        const BLOCKS_A_READ: usize = 64;
        for first in (0..entry_count).step_by(DIRECTORY_BLOCK * BLOCKS_A_READ) {
            let count = (entry_count - first).min(DIRECTORY_BLOCK * BLOCKS_A_READ);
            let stretch = read_file_range(
                filesystem.as_ref(),
                path,
                directory_start + first * DIRECTORY_ENTRY_LEN,
                count * DIRECTORY_ENTRY_LEN,
            )?;
            for index in 0..count {
                let entry = index * DIRECTORY_ENTRY_LEN;
                let object_ref = ObjRef::new(get_u64(&stretch, entry)?);
                let offset = usize::try_from(get_u64(&stretch, entry + 8)?)
                    .map_err(|_| OQLError::storage_error("base record offset overflow", None))?;
                let length = get_u32(&stretch, entry + 16)? as usize;
                if object_ref.is_null()
                    || previous.is_some_and(|candidate| candidate >= object_ref)
                    || offset
                        .checked_add(length)
                        .is_none_or(|end| end > records_len)
                {
                    return Err(OQLError::storage_error(
                        "base segment object directory is invalid",
                        None,
                    ));
                }
                if (first + index) % DIRECTORY_BLOCK == 0 {
                    fences.push(object_ref);
                }
                previous = Some(object_ref);
            }
        }
        let file = filesystem.open(path).map_err(|error| {
            OQLError::storage_error(&format!("open base segment records: {error}"), None)
        })?;
        Ok(Self {
            path: path.to_path_buf(),
            file: Mutex::new(file),
            fences,
            blocks: Mutex::new((HashMap::new(), VecDeque::new())),
            entry_count,
            directory_start,
            records_start,
            records_len,
            window: Mutex::new((0, Vec::new())),
            last_end: std::sync::atomic::AtomicUsize::new(usize::MAX),
        })
    }

    /// The block of the directory that would hold this reference.
    fn directory_block(&self, block: usize) -> OQLResult<Arc<[u8]>> {
        let mut blocks = self
            .blocks
            .lock()
            .map_err(|_| OQLError::storage_error("base segment directory lock poisoned", None))?;
        if let Some(held) = blocks.0.get(&block) {
            return Ok(held.clone());
        }
        let first = block * DIRECTORY_BLOCK;
        let count = (self.entry_count - first).min(DIRECTORY_BLOCK);
        let read: Arc<[u8]> = {
            let mut file = self.file.lock().map_err(|_| {
                OQLError::storage_error("base segment read handle lock poisoned", None)
            })?;
            file.seek(SeekFrom::Start(
                (self.directory_start + first * DIRECTORY_ENTRY_LEN) as u64,
            ))
            .map_err(|error| {
                OQLError::storage_error(&format!("seek base object directory: {error}"), None)
            })?;
            Arc::from(read_exact_handle(file.as_mut(), count * DIRECTORY_ENTRY_LEN)?)
        };
        if blocks.1.len() >= DIRECTORY_BLOCKS_KEPT {
            if let Some(oldest) = blocks.1.pop_front() {
                blocks.0.remove(&oldest);
            }
        }
        blocks.0.insert(block, read.clone());
        blocks.1.push_back(block);
        Ok(read)
    }

    /// Where the record of this object lies, from the directory.
    fn locate(&self, object_ref: ObjRef) -> OQLResult<Option<Located>> {
        // The last block that begins at or before the reference.
        let Some(block) = self
            .fences
            .partition_point(|first| *first <= object_ref)
            .checked_sub(1)
        else {
            return Ok(None);
        };
        let entries = self.directory_block(block)?;
        let mut low = 0usize;
        let mut high = entries.len() / DIRECTORY_ENTRY_LEN;
        while low < high {
            let middle = low + (high - low) / 2;
            let entry = middle * DIRECTORY_ENTRY_LEN;
            match ObjRef::new(get_u64(&entries, entry)?).cmp(&object_ref) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => {
                    let offset = usize::try_from(get_u64(&entries, entry + 8)?)
                        .map_err(|_| OQLError::storage_error("base record offset overflow", None))?;
                    let length = get_u32(&entries, entry + 16)? as usize;
                    let checksum = get_u32(&entries, entry + 20)?;
                    offset
                        .checked_add(length)
                        .filter(|end| *end <= self.records_len)
                        .ok_or_else(|| {
                            OQLError::storage_error("base record lies outside its region", None)
                        })?;
                    return Ok(Some(Located { offset, length, checksum }));
                }
            }
        }
        Ok(None)
    }

    /// The checkpoint whose records these are.
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Where in the checkpoint the record of this object is, its length
    /// and its checksum, from the directory alone.
    pub(crate) fn place(&self, object_ref: ObjRef) -> OQLResult<Option<(u64, u32, u32)>> {
        Ok(self.locate(object_ref)?.map(|located| {
            (
                (self.records_start + located.offset) as u64,
                located.length as u32,
                located.checksum,
            )
        }))
    }

    /// Whether this segment holds a record for the object, from its
    /// directory alone.
    pub(crate) fn contains(&self, object_ref: ObjRef) -> OQLResult<bool> {
        Ok(self.locate(object_ref)?.is_some())
    }

    pub(crate) fn lookup(&self, object_ref: ObjRef) -> OQLResult<Option<Arc<[u8]>>> {
        let Some(Located { offset, length, checksum }) = self.locate(object_ref)? else {
            return Ok(None);
        };
        let end = offset + length;
        let mut window = self.window.lock().map_err(|_| {
            OQLError::storage_error("base segment read window lock poisoned", None)
        })?;
        // One record read on its own is read alone. The next
        // after it, or one close behind, is part of a run, and
        // a stretch is read for the records that will follow.
        let last_end = self.last_end.swap(end, std::sync::atomic::Ordering::Relaxed);
        let in_a_run = offset >= last_end && offset - last_end <= RECORD_WINDOW / 8;
        if offset < window.0 || end > window.0 + window.1.len() {
            let ahead = if in_a_run { RECORD_WINDOW } else { 0 };
            let length = (end - offset).max(ahead).min(self.records_len - offset);
            let mut file = self.file.lock().map_err(|_| {
                OQLError::storage_error("base segment read handle lock poisoned", None)
            })?;
            file.seek(SeekFrom::Start((self.records_start + offset) as u64))
                .map_err(|error| {
                    OQLError::storage_error(
                        &format!("seek base object record: {error}"),
                        None,
                    )
                })?;
            *window = (offset, read_exact_handle(file.as_mut(), length)?);
        }
        let record = &window.1[offset - window.0..end - window.0];
        if crc32fast::hash(record) != checksum {
            return Err(OQLError::storage_error(
                "base object record checksum mismatch",
                None,
            ));
        }
        Ok(Some(Arc::from(record)))
    }

    /// Resolve a scan batch with one contiguous base-segment read. Object
    /// records are physically ordered by `ObjRef`, so rows from one collection
    /// normally occupy one compact span even when logical scan order differs.
    pub(crate) fn lookup_many(&self, object_refs: &[ObjRef]) -> OQLResult<Vec<Option<Arc<[u8]>>>> {
        let locate = |object_ref: ObjRef| self.locate(object_ref);
        let located = object_refs
            .iter()
            .copied()
            .map(locate)
            .collect::<OQLResult<Vec<_>>>()?;
        // Read the records in runs of nearby bytes. Records requested
        // together may be adjacent (a scan) or scattered across the whole
        // segment (an index order); reading one span from the first to the
        // last would then read almost the entire file for every batch.
        // Records closer than this are worth one read; farther apart, the
        // bytes between them are skipped.
        const MAX_GAP: usize = 16 * 1024;
        let mut by_offset: Vec<usize> = (0..located.len())
            .filter(|index| located[*index].is_some())
            .collect();
        by_offset.sort_unstable_by_key(|index| located[*index].map(|entry| entry.offset));

        let mut records: Vec<Option<Arc<[u8]>>> = vec![None; object_refs.len()];
        let mut file = self
            .file
            .lock()
            .map_err(|_| OQLError::storage_error("base segment read handle lock poisoned", None))?;
        let mut run_start = 0;
        while run_start < by_offset.len() {
            let first = located[by_offset[run_start]].expect("only located records are queued");
            let mut run_end = run_start + 1;
            let mut span_end = first.offset + first.length;
            while let Some(next) = by_offset
                .get(run_end)
                .and_then(|index| located[*index])
                .filter(|next| next.offset <= span_end + MAX_GAP)
            {
                span_end = span_end.max(next.offset + next.length);
                run_end += 1;
            }

            file.seek(SeekFrom::Start((self.records_start + first.offset) as u64))
                .map_err(|error| {
                    OQLError::storage_error(&format!("seek base record batch: {error}"), None)
                })?;
            let span = read_exact_handle(file.as_mut(), span_end - first.offset)?;
            for index in &by_offset[run_start..run_end] {
                let entry = located[*index].expect("only located records are queued");
                let start = entry.offset - first.offset;
                let record = &span[start..start + entry.length];
                if crc32fast::hash(record) != entry.checksum {
                    return Err(OQLError::storage_error(
                        "base object record checksum mismatch",
                        None,
                    ));
                }
                records[*index] = Some(Arc::from(record));
            }
            run_start = run_end;
        }
        Ok(records)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Manifest {
    pub sequence: u64,
    pub checkpoint_lsn: u64,
    pub segment_len: u64,
    pub segment_checksum: u32,
    pub live_objects: u64,
    /// Slot containing this manifest copy.
    pub slot: u8,
    /// Slot containing the full base segment. Format 1 used `slot` for both.
    pub segment_slot: u8,
    /// Optional cumulative WAL delta layered over the base segment.
    pub delta_len: u64,
    pub delta_checksum: u32,
    /// Whether this manifest publishes a matching cumulative OWLD record root.
    pub has_record_root: bool,
    /// Whether this manifest publishes a matching cumulative OWLI index root.
    pub has_index_root: bool,
}

#[cfg(test)]
pub(crate) fn encode_segment(image: &CheckpointImage) -> OQLResult<Vec<u8>> {
    let metadata = bincode::serialize(&image.metadata).map_err(|error| {
        OQLError::serialization_error(&format!("cannot encode checkpoint metadata: {error}"), None)
    })?;
    let metadata_len = u32::try_from(metadata.len())
        .map_err(|_| OQLError::storage_error("checkpoint metadata is too large", None))?;
    let entry_count = u32::try_from(image.records.len())
        .map_err(|_| OQLError::storage_error("checkpoint has too many objects", None))?;
    let directory_len = image
        .records
        .len()
        .checked_mul(DIRECTORY_ENTRY_LEN)
        .ok_or_else(|| OQLError::storage_error("checkpoint directory overflow", None))?;
    let directory_len_u32 = u32::try_from(directory_len)
        .map_err(|_| OQLError::storage_error("checkpoint directory is too large", None))?;

    let mut records = image.records.iter().collect::<Vec<_>>();
    records.sort_by_key(|(object_ref, _)| object_ref.packed());
    let records_len = records.iter().try_fold(0usize, |total, (_, record)| {
        total
            .checked_add(record.len())
            .ok_or_else(|| OQLError::storage_error("checkpoint record region overflow", None))
    })?;
    let (indexes, index_page_count) = encode_indexes(&image.indexes)?;
    let typed_segments_len = image
        .typed_segments
        .iter()
        .try_fold(0usize, |total, segment| total.checked_add(segment.len()))
        .ok_or_else(|| OQLError::storage_error("typed segment region overflow", None))?;
    let typed_locator = encode_typed_locator(&image.typed_segments)?;
    let index_count = u32::try_from(index_page_count)
        .map_err(|_| OQLError::storage_error("checkpoint has too many index pages", None))?;
    let total_len = SEGMENT_HEADER_LEN
        .checked_add(metadata.len())
        .and_then(|length| length.checked_add(directory_len))
        .and_then(|length| length.checked_add(records_len))
        .and_then(|length| length.checked_add(indexes.len()))
        .and_then(|length| length.checked_add(typed_locator.len()))
        .and_then(|length| length.checked_add(typed_segments_len))
        .ok_or_else(|| OQLError::storage_error("checkpoint segment length overflow", None))?;
    let total_len_u64 = u64::try_from(total_len)
        .map_err(|_| OQLError::storage_error("checkpoint segment is too large", None))?;

    let mut segment = vec![0u8; total_len];
    segment[0..4].copy_from_slice(&SEGMENT_MAGIC);
    put_u16(&mut segment, 4, SEGMENT_VERSION);
    put_u16(&mut segment, 6, SEGMENT_HEADER_LEN as u16);
    put_u64(&mut segment, 8, image.sequence);
    put_u64(&mut segment, 16, image.checkpoint_lsn);
    put_u32(&mut segment, 24, metadata_len);
    put_u32(&mut segment, 28, entry_count);
    put_u32(&mut segment, 32, directory_len_u32);
    put_u32(&mut segment, 36, index_count);
    put_u64(&mut segment, 40, records_len as u64);
    put_u64(&mut segment, 48, total_len_u64);
    put_u64(&mut segment, 60, typed_segments_len as u64);
    put_u64(&mut segment, 72, typed_locator.len() as u64);

    let metadata_start = SEGMENT_HEADER_LEN;
    let directory_start = metadata_start + metadata.len();
    let records_start = directory_start + directory_len;
    segment[metadata_start..directory_start].copy_from_slice(&metadata);

    let mut record_offset = 0usize;
    for (index, (object_ref, record)) in records.into_iter().enumerate() {
        let entry = directory_start + index * DIRECTORY_ENTRY_LEN;
        put_u64(&mut segment, entry, object_ref.packed());
        put_u64(&mut segment, entry + 8, record_offset as u64);
        put_u32(
            &mut segment,
            entry + 16,
            u32::try_from(record.len())
                .map_err(|_| OQLError::storage_error("object record is too large", None))?,
        );
        put_u32(&mut segment, entry + 20, crc32fast::hash(record));
        let destination = records_start + record_offset;
        segment[destination..destination + record.len()].copy_from_slice(record);
        record_offset += record.len();
    }
    let indexes_start = records_start + records_len;
    let typed_locator_start = indexes_start + indexes.len();
    let typed_segments_start = typed_locator_start + typed_locator.len();
    segment[indexes_start..typed_locator_start].copy_from_slice(&indexes);
    segment[typed_locator_start..typed_segments_start].copy_from_slice(&typed_locator);
    let mut typed_cursor = typed_segments_start;
    for typed in &image.typed_segments {
        segment[typed_cursor..typed_cursor + typed.len()].copy_from_slice(typed);
        typed_cursor += typed.len();
    }
    let root_checksum = checkpoint_root_checksum(
        &segment[..SEGMENT_HEADER_LEN],
        &[&segment[metadata_start..records_start]],
    );
    put_u32(&mut segment, 68, root_checksum);
    let checksum = checksum_with_zeroed_field(&segment, 56);
    put_u32(&mut segment, 56, checksum);
    Ok(segment)
}

#[cfg(test)]
pub(crate) fn decode_segment(segment: &[u8]) -> OQLResult<CheckpointImage> {
    if segment.len() < SEGMENT_HEADER_LEN || segment[0..4] != SEGMENT_MAGIC {
        return Err(OQLError::storage_error(
            "invalid checkpoint segment header",
            None,
        ));
    }
    if get_u16(segment, 4)? != SEGMENT_VERSION
        || get_u16(segment, 6)? as usize != SEGMENT_HEADER_LEN
    {
        return Err(OQLError::storage_error(
            "unsupported checkpoint segment format",
            None,
        ));
    }
    let metadata_len = get_u32(segment, 24)? as usize;
    let directory_len = get_u32(segment, 32)? as usize;
    let root_end = SEGMENT_HEADER_LEN
        .checked_add(metadata_len)
        .and_then(|end| end.checked_add(directory_len))
        .filter(|end| *end <= segment.len())
        .ok_or_else(|| OQLError::storage_error("checkpoint root is truncated", None))?;
    if checkpoint_root_checksum(
        &segment[..SEGMENT_HEADER_LEN],
        &[&segment[SEGMENT_HEADER_LEN..root_end]],
    ) != get_u32(segment, 68)?
    {
        return Err(OQLError::storage_error(
            "checkpoint root checksum mismatch",
            None,
        ));
    }
    if get_u64(segment, 48)? != segment.len() as u64 {
        return Err(OQLError::storage_error(
            "checkpoint segment length does not match header",
            None,
        ));
    }
    if checksum_with_zeroed_field(segment, 56) != get_u32(segment, 56)? {
        return Err(OQLError::storage_error(
            "checkpoint segment checksum mismatch",
            None,
        ));
    }

    let sequence = get_u64(segment, 8)?;
    let checkpoint_lsn = get_u64(segment, 16)?;
    let entry_count = get_u32(segment, 28)? as usize;
    let index_count = get_u32(segment, 36)? as usize;
    let typed_segments_len = usize::try_from(get_u64(segment, 60)?)
        .map_err(|_| OQLError::storage_error("typed segment region is too large", None))?;
    let typed_locator_len = usize::try_from(get_u64(segment, 72)?)
        .map_err(|_| OQLError::storage_error("typed locator region is too large", None))?;
    let records_len = usize::try_from(get_u64(segment, 40)?)
        .map_err(|_| OQLError::storage_error("checkpoint record length overflow", None))?;
    if directory_len
        != entry_count
            .checked_mul(DIRECTORY_ENTRY_LEN)
            .ok_or_else(|| OQLError::storage_error("checkpoint directory length overflow", None))?
    {
        return Err(OQLError::storage_error(
            "checkpoint directory length is invalid",
            None,
        ));
    }
    let metadata_start = SEGMENT_HEADER_LEN;
    let directory_start = checked_end(metadata_start, metadata_len, segment.len())?;
    let records_start = checked_end(directory_start, directory_len, segment.len())?;
    let records_end = checked_end(records_start, records_len, segment.len())?;
    let typed_segments_start = segment
        .len()
        .checked_sub(typed_segments_len)
        .filter(|start| *start >= records_end)
        .ok_or_else(|| {
            OQLError::storage_error("checkpoint typed segment region is truncated", None)
        })?;
    let typed_locator_start = typed_segments_start
        .checked_sub(typed_locator_len)
        .filter(|start| *start >= records_end)
        .ok_or_else(|| OQLError::storage_error("typed locator region is truncated", None))?;
    let metadata: CheckpointMetadata =
        bincode::deserialize(&segment[metadata_start..directory_start]).map_err(|error| {
            OQLError::serialization_error(
                &format!("cannot decode checkpoint metadata: {error}"),
                None,
            )
        })?;

    let mut seen = HashSet::with_capacity(entry_count);
    let mut records = Vec::with_capacity(entry_count);
    for index in 0..entry_count {
        let entry = directory_start + index * DIRECTORY_ENTRY_LEN;
        let object_ref = ObjRef::new(get_u64(segment, entry)?);
        if object_ref.is_null() || !seen.insert(object_ref) {
            return Err(OQLError::storage_error(
                "checkpoint directory contains an invalid object reference",
                None,
            ));
        }
        let offset = usize::try_from(get_u64(segment, entry + 8)?)
            .map_err(|_| OQLError::storage_error("checkpoint record offset overflow", None))?;
        let length = get_u32(segment, entry + 16)? as usize;
        let expected_checksum = get_u32(segment, entry + 20)?;
        let end = checked_end(offset, length, records_len)?;
        let record = Arc::<[u8]>::from(&segment[records_start + offset..records_start + end]);
        if crc32fast::hash(&record) != expected_checksum {
            return Err(OQLError::storage_error(
                "checkpoint object record checksum mismatch",
                None,
            ));
        }
        records.push((object_ref, record));
    }
    decode_typed_locator(Arc::from(
        &segment[typed_locator_start..typed_segments_start],
    ))?;
    let indexes = decode_indexes(&segment[records_end..typed_locator_start], index_count)?;
    let typed_segments = TypedSegment::decode_all(&segment[typed_segments_start..])?
        .into_iter()
        .map(|segment| segment.encode().map(Arc::from))
        .collect::<OQLResult<Vec<_>>>()?;
    Ok(CheckpointImage {
        segment_spool: None,
        record_spool: None,
        sequence,
        checkpoint_lsn,
        metadata,
        records,
        indexes,
        typed_segments,
    })
}

#[cfg(test)]
fn encode_indexes(indexes: &[CheckpointIndex]) -> OQLResult<(Vec<u8>, usize)> {
    let mut ordered = indexes.iter().collect::<Vec<_>>();
    ordered.sort_by(|left, right| (&left.schema, &left.name).cmp(&(&right.schema, &right.name)));
    let mut output = Vec::new();
    let mut page_count = 0usize;
    for index in ordered {
        let ranges = plan_index_pages(index)?;
        let last_page = ranges.len() - 1;
        for (page, range) in ranges.into_iter().enumerate() {
            output.extend_from_slice(&encode_index_page(
                index,
                range,
                page == 0,
                page == last_page,
            )?);
            page_count += 1;
        }
    }
    Ok((output, page_count))
}

fn index_entry_len(key: &[u8], postings: &[ObjRef]) -> OQLResult<usize> {
    if key.is_empty() || postings.is_empty() {
        return Err(OQLError::storage_error(
            "index snapshot contains an empty key or posting list",
            None,
        ));
    }
    let _ = u32::try_from(key.len())
        .map_err(|_| OQLError::storage_error("index key is too large", None))?;
    let _ = u32::try_from(postings.len())
        .map_err(|_| OQLError::storage_error("index posting list is too large", None))?;
    8usize
        .checked_add(key.len())
        .and_then(|length| length.checked_add(postings.len().checked_mul(8)?))
        .ok_or_else(|| OQLError::storage_error("index entry length overflow", None))
}

fn plan_index_pages(index: &CheckpointIndex) -> OQLResult<Vec<Range<usize>>> {
    let _ = u16::try_from(index.schema.len())
        .map_err(|_| OQLError::storage_error("index schema name is too long", None))?;
    let _ = u16::try_from(index.name.len())
        .map_err(|_| OQLError::storage_error("index name is too long", None))?;
    let _ = u32::try_from(index.entries.len())
        .map_err(|_| OQLError::storage_error("index has too many keys", None))?;
    let fixed = INDEX_BLOCK_HEADER_LEN
        .checked_add(index.schema.len())
        .and_then(|length| length.checked_add(index.name.len()))
        .and_then(|length| length.checked_add(INDEX_ROUTING_HEADER_LEN))
        .ok_or_else(|| OQLError::storage_error("index page length overflow", None))?;
    if index.entries.is_empty() {
        return Ok(vec![0..0]);
    }
    let mut ranges = Vec::new();
    let mut start = 0usize;
    while start < index.entries.len() {
        let mut end = start;
        let mut length = fixed;
        while end < index.entries.len() {
            let (key, postings) = &index.entries[end];
            let entry_len = index_entry_len(key, postings)?;
            let first_key_len = index.entries[start].0.len();
            let candidate_len = length
                .checked_add(entry_len)
                .and_then(|length| length.checked_add(first_key_len))
                .and_then(|length| length.checked_add(key.len()))
                .ok_or_else(|| OQLError::storage_error("index page length overflow", None))?;
            if end > start && candidate_len > INDEX_PAGE_TARGET_BYTES {
                break;
            }
            length = length
                .checked_add(entry_len)
                .ok_or_else(|| OQLError::storage_error("index page length overflow", None))?;
            end += 1;
        }
        ranges.push(start..end);
        start = end;
    }
    Ok(ranges)
}

fn encoded_index_page_len(index: &CheckpointIndex, range: Range<usize>) -> OQLResult<usize> {
    range.clone().try_fold(
        INDEX_BLOCK_HEADER_LEN
            .checked_add(index.schema.len())
            .and_then(|length| length.checked_add(index.name.len()))
            .and_then(|length| length.checked_add(INDEX_ROUTING_HEADER_LEN))
            .and_then(|length| {
                index.entries[range.clone()]
                    .first()
                    .map(|entry| entry.0.len())
                    .unwrap_or(0)
                    .checked_add(
                        index.entries[range.clone()]
                            .last()
                            .map(|entry| entry.0.len())
                            .unwrap_or(0),
                    )
                    .and_then(|keys| length.checked_add(keys))
            })
            .ok_or_else(|| OQLError::storage_error("index page length overflow", None))?,
        |length, entry| {
            let (key, postings) = &index.entries[entry];
            length
                .checked_add(index_entry_len(key, postings)?)
                .ok_or_else(|| OQLError::storage_error("index page length overflow", None))
        },
    )
}

fn encode_index_page(
    index: &CheckpointIndex,
    range: Range<usize>,
    first: bool,
    last: bool,
) -> OQLResult<Vec<u8>> {
    let total_len = encoded_index_page_len(index, range.clone())?;
    let mut output = vec![0; INDEX_BLOCK_HEADER_LEN];
    put_u16(&mut output, 0, index.schema.len() as u16);
    put_u16(&mut output, 2, index.name.len() as u16);
    put_u32(&mut output, 4, (range.end - range.start) as u32);
    put_u64(&mut output, 8, (total_len - INDEX_BLOCK_HEADER_LEN) as u64);
    output[20] = u8::from(index.unique);
    output[21] = INDEX_PAGE_FORMAT
        | INDEX_PAGE_ROUTING
        | if first { INDEX_PAGE_FIRST } else { 0 }
        | if last { INDEX_PAGE_LAST } else { 0 };
    output.extend_from_slice(index.schema.as_bytes());
    output.extend_from_slice(index.name.as_bytes());
    let first_key = index.entries[range.clone()]
        .first()
        .map(|entry| entry.0.as_slice())
        .unwrap_or_default();
    let last_key = index.entries[range.clone()]
        .last()
        .map(|entry| entry.0.as_slice())
        .unwrap_or_default();
    let posting_count =
        index.entries[range.clone()]
            .iter()
            .try_fold(0usize, |count, (_, postings)| {
                count.checked_add(postings.len()).ok_or_else(|| {
                    OQLError::storage_error("index page posting count overflow", None)
                })
            })?;
    output.extend_from_slice(&(first_key.len() as u32).to_le_bytes());
    output.extend_from_slice(&(last_key.len() as u32).to_le_bytes());
    output.extend_from_slice(&(posting_count as u64).to_le_bytes());
    output.extend_from_slice(first_key);
    output.extend_from_slice(last_key);
    let routing_checksum = crc32fast::hash(&output[INDEX_BLOCK_HEADER_LEN..]);
    put_u32(&mut output, 24, routing_checksum);
    for (key, postings) in &index.entries[range] {
        output.extend_from_slice(&(key.len() as u32).to_le_bytes());
        output.extend_from_slice(&(postings.len() as u32).to_le_bytes());
        output.extend_from_slice(key);
        for object_ref in postings {
            output.extend_from_slice(&object_ref.packed().to_le_bytes());
        }
    }
    let checksum = checksum_with_zeroed_field(&output, 16);
    put_u32(&mut output, 16, checksum);
    Ok(output)
}

#[cfg(test)]
fn decode_indexes(bytes: &[u8], count: usize) -> OQLResult<Vec<CheckpointIndex>> {
    let mut cursor = 0usize;
    let mut indexes = Vec::with_capacity(count);
    let mut identities = HashSet::with_capacity(count);
    let mut open_identity: Option<(String, String, bool)> = None;
    for _ in 0..count {
        let header_end = checked_end(cursor, INDEX_BLOCK_HEADER_LEN, bytes.len())?;
        let payload_len = usize::try_from(get_u64(bytes, cursor + 8)?)
            .map_err(|_| OQLError::storage_error("index block length overflow", None))?;
        let block_end = checked_end(header_end, payload_len, bytes.len())?;
        let page = decode_index_page(&bytes[cursor..header_end], &bytes[header_end..block_end])?;
        let identity = (page.schema.clone(), page.name.clone(), page.unique);
        if page.first {
            if open_identity.is_some()
                || !identities.insert((page.schema.clone(), page.name.clone()))
            {
                return Err(OQLError::storage_error(
                    "duplicate or interrupted checkpoint index page chain",
                    None,
                ));
            }
            indexes.push(CheckpointIndex {
                spooled: None,
                schema: page.schema,
                name: page.name,
                unique: page.unique,
                entries: page.entries,
            });
        } else if open_identity.as_ref() == Some(&identity) {
            let index = indexes.last_mut().ok_or_else(|| {
                OQLError::storage_error("checkpoint index page chain has no first page", None)
            })?;
            index.entries.extend(page.entries);
        } else {
            return Err(OQLError::storage_error(
                "checkpoint index page chain changes identity",
                None,
            ));
        }
        open_identity = (!page.last).then_some(identity);
        cursor = block_end;
    }
    if cursor != bytes.len() || open_identity.is_some() {
        return Err(OQLError::storage_error(
            "checkpoint index region has trailing bytes",
            None,
        ));
    }
    Ok(indexes)
}

fn decode_index_page(header: &[u8], payload: &[u8]) -> OQLResult<CheckpointIndexPage> {
    if header.len() != INDEX_BLOCK_HEADER_LEN
        || get_u64(header, 8)? != payload.len() as u64
        || header[22..24].iter().any(|byte| *byte != 0)
        || header[28..].iter().any(|byte| *byte != 0)
    {
        return Err(OQLError::storage_error(
            "checkpoint index block header is invalid",
            None,
        ));
    }
    let mut checksum_header = [0; INDEX_BLOCK_HEADER_LEN];
    checksum_header.copy_from_slice(header);
    checksum_header[16..20].fill(0);
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&checksum_header);
    hasher.update(payload);
    if hasher.finalize() != get_u32(header, 16)? {
        return Err(OQLError::storage_error(
            "checkpoint index block checksum mismatch",
            None,
        ));
    }
    let schema_len = get_u16(header, 0)? as usize;
    let name_len = get_u16(header, 2)? as usize;
    let entry_count = get_u32(header, 4)? as usize;
    let flags = header[21];
    let (first, last) = if flags == 0 {
        (true, true)
    } else if flags & !(INDEX_PAGE_FORMAT | INDEX_PAGE_ROUTING | INDEX_PAGE_FIRST | INDEX_PAGE_LAST)
        != 0
        || flags & INDEX_PAGE_FORMAT == 0
    {
        return Err(OQLError::storage_error(
            "checkpoint index page flags are invalid",
            None,
        ));
    } else {
        (flags & INDEX_PAGE_FIRST != 0, flags & INDEX_PAGE_LAST != 0)
    };
    let unique = match header[20] {
        0 => false,
        1 => true,
        _ => {
            return Err(OQLError::storage_error(
                "invalid index uniqueness flag",
                None,
            ))
        }
    };
    let mut cursor = 0usize;
    let schema_end = checked_end(cursor, schema_len, payload.len())?;
    let schema = std::str::from_utf8(&payload[cursor..schema_end])
        .map_err(|_| OQLError::storage_error("index schema is not UTF-8", None))?
        .to_string();
    cursor = schema_end;
    let name_end = checked_end(cursor, name_len, payload.len())?;
    let name = std::str::from_utf8(&payload[cursor..name_end])
        .map_err(|_| OQLError::storage_error("index name is not UTF-8", None))?
        .to_string();
    cursor = name_end;
    let (first_key, last_key, persisted_posting_count) = if flags & INDEX_PAGE_ROUTING != 0 {
        let routing_end = checked_end(cursor, INDEX_ROUTING_HEADER_LEN, payload.len())?;
        let first_len = get_u32(payload, cursor)? as usize;
        let last_len = get_u32(payload, cursor + 4)? as usize;
        let posting_count = usize::try_from(get_u64(payload, cursor + 8)?)
            .map_err(|_| OQLError::storage_error("index posting count overflow", None))?;
        let first_end = checked_end(routing_end, first_len, payload.len())?;
        let last_end = checked_end(first_end, last_len, payload.len())?;
        let routing_checksum = crc32fast::hash(&payload[..last_end]);
        if routing_checksum != get_u32(header, 24)? {
            return Err(OQLError::storage_error(
                "checkpoint index routing checksum mismatch",
                None,
            ));
        }
        cursor = last_end;
        (
            (first_len != 0).then(|| payload[routing_end..first_end].to_vec()),
            (last_len != 0).then(|| payload[first_end..last_end].to_vec()),
            Some(posting_count),
        )
    } else {
        (None, None, None)
    };
    let mut entries = Vec::with_capacity(entry_count);
    for _ in 0..entry_count {
        let entry_header_end = checked_end(cursor, 8, payload.len())?;
        let key_len = get_u32(payload, cursor)? as usize;
        let posting_count = get_u32(payload, cursor + 4)? as usize;
        if key_len == 0 || posting_count == 0 {
            return Err(OQLError::storage_error(
                "empty checkpoint index entry",
                None,
            ));
        }
        let key_end = checked_end(entry_header_end, key_len, payload.len())?;
        let postings_end = checked_end(
            key_end,
            posting_count
                .checked_mul(8)
                .ok_or_else(|| OQLError::storage_error("index posting length overflow", None))?,
            payload.len(),
        )?;
        let key = payload[entry_header_end..key_end].to_vec();
        let mut postings = Vec::with_capacity(posting_count);
        let mut seen = HashSet::with_capacity(posting_count);
        for chunk in payload[key_end..postings_end].chunks_exact(8) {
            let object_ref = ObjRef::new(u64::from_le_bytes(chunk.try_into().unwrap()));
            if object_ref.is_null() || !seen.insert(object_ref) {
                return Err(OQLError::storage_error(
                    "invalid checkpoint index posting",
                    None,
                ));
            }
            postings.push(object_ref);
        }
        if entries.last().is_some_and(|(previous, _)| previous >= &key)
            || postings.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(OQLError::storage_error(
                "checkpoint index entries are not strictly ordered",
                None,
            ));
        }
        entries.push((key, postings));
        cursor = postings_end;
    }
    if cursor != payload.len() {
        return Err(OQLError::storage_error(
            "index block has trailing bytes",
            None,
        ));
    }
    let decoded_posting_count = entries.iter().try_fold(0usize, |count, (_, postings)| {
        count
            .checked_add(postings.len())
            .ok_or_else(|| OQLError::storage_error("index posting count overflow", None))
    })?;
    let decoded_first_key = entries.first().map(|entry| entry.0.clone());
    let decoded_last_key = entries.last().map(|entry| entry.0.clone());
    if persisted_posting_count.is_some_and(|count| count != decoded_posting_count)
        || first_key
            .as_ref()
            .is_some_and(|key| Some(key) != decoded_first_key.as_ref())
        || last_key
            .as_ref()
            .is_some_and(|key| Some(key) != decoded_last_key.as_ref())
        || (entry_count == 0 && (first_key.is_some() || last_key.is_some()))
    {
        return Err(OQLError::storage_error(
            "checkpoint index routing metadata does not match its entries",
            None,
        ));
    }
    Ok(CheckpointIndexPage {
        schema,
        name,
        unique,
        first,
        last,
        entries,
        first_key: first_key.or(decoded_first_key),
        last_key: last_key.or(decoded_last_key),
        posting_count: decoded_posting_count,
        routing_only: false,
        location: None,
    })
}

fn decode_index_page_routing(header: &[u8], routing: &[u8]) -> OQLResult<CheckpointIndexPage> {
    if header.len() != INDEX_BLOCK_HEADER_LEN
        || get_u64(header, 8)? < routing.len() as u64
        || header[22..24].iter().any(|byte| *byte != 0)
        || header[28..].iter().any(|byte| *byte != 0)
    {
        return Err(OQLError::storage_error(
            "checkpoint index routing header is invalid",
            None,
        ));
    }
    let flags = header[21];
    if flags & INDEX_PAGE_ROUTING == 0
        || flags & !(INDEX_PAGE_FORMAT | INDEX_PAGE_ROUTING | INDEX_PAGE_FIRST | INDEX_PAGE_LAST)
            != 0
        || flags & INDEX_PAGE_FORMAT == 0
    {
        return Err(OQLError::storage_error(
            "checkpoint index routing flags are invalid",
            None,
        ));
    }
    let unique = match header[20] {
        0 => false,
        1 => true,
        _ => {
            return Err(OQLError::storage_error(
                "invalid index uniqueness flag",
                None,
            ))
        }
    };
    let schema_len = get_u16(header, 0)? as usize;
    let name_len = get_u16(header, 2)? as usize;
    let entry_count = get_u32(header, 4)? as usize;
    let identity_end = schema_len
        .checked_add(name_len)
        .ok_or_else(|| OQLError::storage_error("index identity length overflow", None))?;
    let routing_header_end = checked_end(identity_end, INDEX_ROUTING_HEADER_LEN, routing.len())?;
    let first_len = get_u32(routing, identity_end)? as usize;
    let last_len = get_u32(routing, identity_end + 4)? as usize;
    let posting_count = usize::try_from(get_u64(routing, identity_end + 8)?)
        .map_err(|_| OQLError::storage_error("index posting count overflow", None))?;
    let first_end = checked_end(routing_header_end, first_len, routing.len())?;
    let last_end = checked_end(first_end, last_len, routing.len())?;
    if last_end != routing.len()
        || crc32fast::hash(routing) != get_u32(header, 24)?
        || (entry_count == 0 && (first_len != 0 || last_len != 0 || posting_count != 0))
        || (entry_count != 0 && (first_len == 0 || last_len == 0 || posting_count < entry_count))
        || routing[routing_header_end..first_end] > routing[first_end..last_end]
    {
        return Err(OQLError::storage_error(
            "checkpoint index routing metadata is invalid",
            None,
        ));
    }
    let schema = std::str::from_utf8(&routing[..schema_len])
        .map_err(|_| OQLError::storage_error("index schema is not UTF-8", None))?
        .to_string();
    let name = std::str::from_utf8(&routing[schema_len..identity_end])
        .map_err(|_| OQLError::storage_error("index name is not UTF-8", None))?
        .to_string();
    Ok(CheckpointIndexPage {
        schema,
        name,
        unique,
        first: flags & INDEX_PAGE_FIRST != 0,
        last: flags & INDEX_PAGE_LAST != 0,
        entries: Vec::new(),
        first_key: (first_len != 0).then(|| routing[routing_header_end..first_end].to_vec()),
        last_key: (last_len != 0).then(|| routing[first_end..last_end].to_vec()),
        posting_count,
        routing_only: true,
        location: None,
    })
}

impl Manifest {
    pub(crate) fn encode(self) -> [u8; MANIFEST_LEN] {
        let mut manifest = [0u8; MANIFEST_LEN];
        manifest[0..4].copy_from_slice(&MANIFEST_MAGIC);
        put_u16(&mut manifest, 4, MANIFEST_VERSION);
        put_u16(&mut manifest, 6, MANIFEST_LEN as u16);
        put_u64(&mut manifest, 8, self.sequence);
        put_u64(&mut manifest, 16, self.checkpoint_lsn);
        put_u64(&mut manifest, 24, self.segment_len);
        put_u32(&mut manifest, 32, self.segment_checksum);
        let locations = u32::from(self.slot)
            | (u32::from(self.segment_slot) << 8)
            | (u32::from(self.has_record_root) << 16)
            | (u32::from(self.has_index_root) << 17);
        put_u32(&mut manifest, 36, locations);
        put_u64(&mut manifest, 40, self.live_objects);
        put_u64(&mut manifest, 52, self.delta_len);
        put_u32(&mut manifest, 60, self.delta_checksum);
        let checksum = checksum_with_zeroed_field(&manifest, 48);
        put_u32(&mut manifest, 48, checksum);
        manifest
    }

    pub(crate) fn decode(bytes: &[u8]) -> OQLResult<Self> {
        if bytes.len() != MANIFEST_LEN || bytes[0..4] != MANIFEST_MAGIC {
            return Err(OQLError::storage_error(
                "invalid checkpoint manifest header",
                None,
            ));
        }
        let version = get_u16(bytes, 4)?;
        if !matches!(version, 1 | MANIFEST_VERSION) || get_u16(bytes, 6)? as usize != MANIFEST_LEN {
            return Err(OQLError::storage_error(
                "unsupported checkpoint manifest format",
                None,
            ));
        }
        if checksum_with_zeroed_field(bytes, 48) != get_u32(bytes, 48)? {
            return Err(OQLError::storage_error(
                "checkpoint manifest checksum mismatch",
                None,
            ));
        }
        let locations = get_u32(bytes, 36)?;
        let slot = (locations & 0xff) as u8;
        let segment_slot = if version == 1 {
            slot
        } else {
            ((locations >> 8) & 0xff) as u8
        };
        let has_record_root = version != 1 && ((locations >> 16) & 1) != 0;
        let has_index_root = version != 1 && ((locations >> 17) & 1) != 0;
        let known_location_bits = if version == 1 {
            0x0000_0001
        } else {
            0x0003_0101
        };
        if slot > 1 || segment_slot > 1 || locations & !known_location_bits != 0 {
            return Err(OQLError::storage_error(
                "checkpoint manifest slot is invalid",
                None,
            ));
        }
        Ok(Self {
            sequence: get_u64(bytes, 8)?,
            checkpoint_lsn: get_u64(bytes, 16)?,
            segment_len: get_u64(bytes, 24)?,
            segment_checksum: get_u32(bytes, 32)?,
            live_objects: get_u64(bytes, 40)?,
            slot,
            segment_slot,
            delta_len: if version == 1 { 0 } else { get_u64(bytes, 52)? },
            delta_checksum: if version == 1 { 0 } else { get_u32(bytes, 60)? },
            has_record_root,
            has_index_root,
        })
    }
}

fn checksum_with_zeroed_field(bytes: &[u8], checksum_offset: usize) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&bytes[..checksum_offset]);
    hasher.update(&[0; 4]);
    hasher.update(&bytes[checksum_offset + 4..]);
    hasher.finalize()
}

fn checkpoint_root_checksum(header: &[u8], roots: &[&[u8]]) -> u32 {
    let mut hasher = crc32fast::Hasher::new();
    hasher.update(&header[..56]);
    hasher.update(&[0; 4]);
    hasher.update(&header[60..68]);
    hasher.update(&[0; 4]);
    for root in roots {
        hasher.update(root);
    }
    hasher.finalize()
}

fn checked_end(start: usize, length: usize, limit: usize) -> OQLResult<usize> {
    let end = start
        .checked_add(length)
        .ok_or_else(|| OQLError::storage_error("checkpoint region length overflow", None))?;
    if end > limit {
        return Err(OQLError::storage_error(
            "checkpoint region is truncated",
            None,
        ));
    }
    Ok(end)
}

fn put_u16(output: &mut [u8], offset: usize, value: u16) {
    output[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}
fn put_u32(output: &mut [u8], offset: usize, value: u32) {
    output[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}
fn put_u64(output: &mut [u8], offset: usize, value: u64) {
    output[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}
fn get_u16(input: &[u8], offset: usize) -> OQLResult<u16> {
    Ok(u16::from_le_bytes(
        input
            .get(offset..offset + 2)
            .ok_or_else(|| OQLError::storage_error("truncated checkpoint integer", None))?
            .try_into()
            .unwrap(),
    ))
}
fn get_u32(input: &[u8], offset: usize) -> OQLResult<u32> {
    Ok(u32::from_le_bytes(
        input
            .get(offset..offset + 4)
            .ok_or_else(|| OQLError::storage_error("truncated checkpoint integer", None))?
            .try_into()
            .unwrap(),
    ))
}
fn get_u64(input: &[u8], offset: usize) -> OQLResult<u64> {
    Ok(u64::from_le_bytes(
        input
            .get(offset..offset + 8)
            .ok_or_else(|| OQLError::storage_error("truncated checkpoint integer", None))?
            .try_into()
            .unwrap(),
    ))
}

fn read_file_range(
    filesystem: &dyn FileSystem,
    path: &Path,
    offset: usize,
    length: usize,
) -> OQLResult<Vec<u8>> {
    let mut file = filesystem
        .open(path)
        .map_err(|error| OQLError::storage_error(&format!("open base segment: {error}"), None))?;
    file.seek(SeekFrom::Start(offset as u64))
        .map_err(|error| OQLError::storage_error(&format!("seek base segment: {error}"), None))?;
    let mut bytes = vec![0; length];
    let mut read = 0;
    while read < length {
        let count = file.read(&mut bytes[read..]).map_err(|error| {
            OQLError::storage_error(&format!("read base segment: {error}"), None)
        })?;
        if count == 0 {
            return Err(OQLError::storage_error("base segment is truncated", None));
        }
        read += count;
    }
    Ok(bytes)
}

fn write_all_handle(file: &mut dyn FileHandle, bytes: &[u8]) -> OQLResult<()> {
    let mut written = 0;
    while written < bytes.len() {
        let count = file.write(&bytes[written..]).map_err(|error| {
            OQLError::storage_error(&format!("write checkpoint segment: {error}"), None)
        })?;
        if count == 0 {
            return Err(OQLError::storage_error(
                "checkpoint segment write made no progress",
                None,
            ));
        }
        written += count;
    }
    Ok(())
}

fn read_exact_handle(file: &mut dyn FileHandle, length: usize) -> OQLResult<Vec<u8>> {
    let mut bytes = vec![0; length];
    let mut read = 0;
    while read < length {
        let count = file.read(&mut bytes[read..]).map_err(|error| {
            OQLError::storage_error(&format!("read checkpoint record: {error}"), None)
        })?;
        if count == 0 {
            return Err(OQLError::storage_error(
                "checkpoint record is truncated",
                None,
            ));
        }
        read += count;
    }
    Ok(bytes)
}

fn read_exact_at(file: &dyn FileHandle, offset: usize, length: usize) -> OQLResult<Vec<u8>> {
    let mut bytes = vec![0; length];
    let mut read = 0usize;
    while read < length {
        let absolute = offset
            .checked_add(read)
            .ok_or_else(|| OQLError::storage_error("checkpoint read offset overflow", None))?;
        let count = file
            .read_at(&mut bytes[read..], absolute as u64)
            .map_err(|error| {
                OQLError::storage_error(&format!("read checkpoint segment: {error}"), None)
            })?;
        if count == 0 {
            return Err(OQLError::storage_error(
                "checkpoint segment is truncated",
                None,
            ));
        }
        read += count;
    }
    Ok(bytes)
}

fn stream_segment_checksums(
    filesystem: &dyn FileSystem,
    path: &Path,
    expected_len: usize,
) -> OQLResult<(u32, u32)> {
    let mut file = filesystem.open(path).map_err(|error| {
        OQLError::storage_error(&format!("open checkpoint segment: {error}"), None)
    })?;
    let mut regular = crc32fast::Hasher::new();
    let mut internal = crc32fast::Hasher::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut offset = 0usize;
    while offset < expected_len {
        let wanted = buffer.len().min(expected_len - offset);
        let mut read = 0;
        while read < wanted {
            let count = file.read(&mut buffer[read..wanted]).map_err(|error| {
                OQLError::storage_error(&format!("read checkpoint segment: {error}"), None)
            })?;
            if count == 0 {
                return Err(OQLError::storage_error(
                    "checkpoint segment is truncated",
                    None,
                ));
            }
            read += count;
        }
        let chunk = &buffer[..wanted];
        regular.update(chunk);
        let checksum_start = 56usize.saturating_sub(offset).min(wanted);
        let checksum_end = 60usize.saturating_sub(offset).min(wanted);
        if checksum_start < checksum_end && offset < 60 && offset + wanted > 56 {
            internal.update(&chunk[..checksum_start]);
            internal.update(&[0; 4][..checksum_end - checksum_start]);
            internal.update(&chunk[checksum_end..]);
        } else {
            internal.update(chunk);
        }
        offset += wanted;
    }
    Ok((regular.finalize(), internal.finalize()))
}

fn as_u32(value: usize, field: &str) -> OQLResult<u32> {
    u32::try_from(value)
        .map_err(|_| OQLError::storage_error(&format!("{field} is too large"), None))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simulation::filesystem::SimulatedFileSystem;
    use std::path::Path;

    #[test]
    fn empty_checkpoint_and_manifest_round_trip() {
        let image = CheckpointImage {
            segment_spool: None,
            record_spool: None,
            sequence: 9,
            checkpoint_lsn: 42,
            metadata: CheckpointMetadata {
                collection_ids: Vec::new(),
                next_collection_id: 1,
                next_object_ids: Vec::new(),
                schemas: Vec::new(),
                compiled_schemas: Vec::new(),
                current_schema_versions: Vec::new(),
                scalar_indexes: Vec::new(),
                vector_indexes: Vec::new(),
            },
            records: Vec::new(),
            indexes: Vec::new(),
            typed_segments: Vec::new(),
        };
        let encoded = encode_segment(&image).unwrap();
        let decoded = decode_segment(&encoded).unwrap();
        assert_eq!(decoded.sequence, 9);
        assert_eq!(decoded.checkpoint_lsn, 42);
        let manifest = Manifest {
            sequence: 9,
            checkpoint_lsn: 42,
            segment_len: encoded.len() as u64,
            segment_checksum: crc32fast::hash(&encoded),
            live_objects: 0,
            slot: 1,
            segment_slot: 0,
            delta_len: 4096,
            delta_checksum: 0x1234_5678,
            has_record_root: true,
            has_index_root: true,
        };
        assert_eq!(Manifest::decode(&manifest.encode()).unwrap(), manifest);
    }

    #[test]
    fn production_reader_accepts_format_two_segment_header() {
        let image = CheckpointImage {
            segment_spool: None,
            record_spool: None,
            sequence: 3,
            checkpoint_lsn: 8,
            metadata: CheckpointMetadata {
                collection_ids: Vec::new(),
                next_collection_id: 1,
                next_object_ids: Vec::new(),
                schemas: Vec::new(),
                compiled_schemas: Vec::new(),
                current_schema_versions: Vec::new(),
                scalar_indexes: Vec::new(),
                vector_indexes: Vec::new(),
            },
            records: Vec::new(),
            indexes: Vec::new(),
            typed_segments: Vec::new(),
        };
        let mut legacy = encode_segment(&image).unwrap();
        legacy.drain(SEGMENT_HEADER_LEN_V2..SEGMENT_HEADER_LEN);
        put_u16(&mut legacy, 4, 2);
        put_u16(&mut legacy, 6, SEGMENT_HEADER_LEN_V2 as u16);
        let legacy_len = legacy.len() as u64;
        put_u64(&mut legacy, 48, legacy_len);
        put_u32(&mut legacy, 56, 0);
        let internal = checksum_with_zeroed_field(&legacy, 56);
        put_u32(&mut legacy, 56, internal);

        let filesystem = SimulatedFileSystem::new(63);
        let path = Path::new("format-two-segment.owl");
        let mut file = filesystem.create(path).unwrap();
        write_all_handle(file.as_mut(), &legacy).unwrap();
        file.sync().unwrap();
        let decoded = decode_segment_file(
            &filesystem,
            path,
            legacy.len() as u64,
            crc32fast::hash(&legacy),
            SegmentVerification::Audit,
        )
        .unwrap();
        assert_eq!(decoded.sequence, 3);
        assert_eq!(decoded.checkpoint_lsn, 8);
        assert!(decoded.typed_segments.is_empty());
    }

    #[test]
    fn streamed_segment_matches_slice_codec_and_decodes_by_range() {
        let object_ref = ObjRef::from_parts(1, 1, 1);
        let large_index_entries = (0u32..4_096)
            .map(|value| {
                (
                    value.to_be_bytes().to_vec(),
                    vec![ObjRef::from_parts(1, value + 1, 1)],
                )
            })
            .collect();
        let image = CheckpointImage {
            segment_spool: None,
            record_spool: None,
            sequence: 7,
            checkpoint_lsn: 11,
            metadata: CheckpointMetadata {
                collection_ids: Vec::new(),
                next_collection_id: 1,
                next_object_ids: Vec::new(),
                schemas: Vec::new(),
                compiled_schemas: Vec::new(),
                current_schema_versions: Vec::new(),
                scalar_indexes: Vec::new(),
                vector_indexes: Vec::new(),
            },
            records: vec![(object_ref, Arc::from(vec![9; 128 * 1024]))],
            indexes: vec![
                CheckpointIndex {
                    spooled: None,
                    schema: "logs".into(),
                    name: "by_timestamp".into(),
                    unique: true,
                    entries: large_index_entries,
                },
                CheckpointIndex {
                    spooled: None,
                    schema: "logs".into(),
                    name: "by_level".into(),
                    unique: false,
                    entries: vec![(b"error".to_vec(), vec![object_ref])],
                },
            ],
            typed_segments: Vec::new(),
        };
        let expected = encode_segment(&image).unwrap();
        let timestamp_ranges = plan_index_pages(&image.indexes[0]).unwrap();
        assert!(timestamp_ranges.len() > 1);
        for (page, range) in timestamp_ranges.iter().cloned().enumerate() {
            assert!(
                encode_index_page(
                    &image.indexes[0],
                    range,
                    page == 0,
                    page + 1 == timestamp_ranges.len(),
                )
                .unwrap()
                .len()
                    <= INDEX_PAGE_TARGET_BYTES
            );
        }
        // Read through the layer that shows a root over parts as one file.
        let filesystem = crate::storage_engine::parts::PartedFileSystem::over(Arc::new(
            SimulatedFileSystem::new(44),
        ));
        let path = Path::new("streamed.owl.segment.0");
        let info = write_segment_file(filesystem.as_ref(), path, &image, usize::MAX).unwrap();
        assert_eq!(info.len, expected.len() as u64);
        assert_eq!(info.checksum, get_u32(&expected, 56).unwrap());
        assert_eq!(
            read_file_range(filesystem.as_ref(), path, 0, expected.len()).unwrap(),
            expected
        );
        let decoded = decode_segment_file(
            filesystem.as_ref(),
            path,
            info.len,
            info.checksum,
            SegmentVerification::Audit,
        )
        .unwrap();
        assert_eq!(decoded.sequence, 7);
        assert_eq!(decoded.checkpoint_lsn, 11);
        let mut records = Vec::new();
        decoded
            .records
            .for_each_chunk(filesystem.as_ref(), 1, |chunk| {
                records.extend(chunk);
                Ok(())
            })
            .unwrap();
        assert_eq!(records[0].0, object_ref);
        assert_eq!(records[0].1.len(), 128 * 1024);
        let mut pages = Vec::new();
        decoded
            .indexes
            .for_each(filesystem.as_ref(), |page| {
                pages.push(page);
                Ok(())
            })
            .unwrap();
        assert!(pages.len() > 2);
        assert_eq!(pages[0].name, "by_level");
        assert!(pages[0].first && pages[0].last);
        let timestamp_pages = pages
            .iter()
            .filter(|page| page.name == "by_timestamp")
            .collect::<Vec<_>>();
        assert!(timestamp_pages.first().unwrap().first);
        assert!(timestamp_pages.last().unwrap().last);
        assert_eq!(
            timestamp_pages
                .iter()
                .map(|page| page.posting_count)
                .sum::<usize>(),
            4_096
        );
        assert!(timestamp_pages.iter().all(|page| page.entries.is_empty()));

        let published = info
            .indexes
            .into_iter()
            .find(|index| index.name == "by_timestamp")
            .unwrap();
        let target_key = image.indexes[0].entries[0].0.clone();
        let damaged_page = published.pages.last().unwrap();
        let damaged_offset = damaged_page.location.offset + damaged_page.location.len - 1;
        let damaged_byte =
            read_file_range(filesystem.as_ref(), path, damaged_offset, 1).unwrap()[0];
        // The checkpoint's bytes are in its one part, at the same offsets.
        let mut file = filesystem
            .open_with_options(
                &crate::storage_engine::parts::part_path(path, 7),
                &crate::simulation::filesystem::FileOptions {
                    read: true,
                    write: true,
                    create: false,
                    truncate: false,
                    append: false,
                },
            )
            .unwrap();
        file.seek(SeekFrom::Start(damaged_offset as u64)).unwrap();
        write_all_handle(file.as_mut(), &[damaged_byte ^ 0xff]).unwrap();
        file.sync().unwrap();
        let base = FileIndexBase::new(
            filesystem,
            published.schema,
            published.name,
            published.unique,
            published.pages,
            Arc::new(IndexPageBound::default()),
        );
        assert_eq!(base.search_key(&target_key).unwrap().len(), 1);
        assert!(!base
            .range_entries(Bound::Unbounded, Bound::Unbounded, Some(1), false)
            .unwrap()
            .is_empty());
        assert!(base
            .range_entries(Bound::Unbounded, Bound::Unbounded, Some(1), true)
            .unwrap_err()
            .contains("checksum"));
        assert!(base
            .search_key(image.indexes[0].entries.last().unwrap().0.as_slice())
            .unwrap_err()
            .contains("checksum"));
    }

    #[test]
    fn legacy_whole_index_block_decodes_as_one_page() {
        let index = CheckpointIndex {
            spooled: None,
            schema: "events".into(),
            name: "by_level".into(),
            unique: false,
            entries: vec![(b"error".to_vec(), vec![ObjRef::from_parts(1, 1, 1)])],
        };
        let mut block = vec![0; INDEX_BLOCK_HEADER_LEN];
        let payload_len = index.schema.len()
            + index.name.len()
            + index_entry_len(&index.entries[0].0, &index.entries[0].1).unwrap();
        put_u16(&mut block, 0, index.schema.len() as u16);
        put_u16(&mut block, 2, index.name.len() as u16);
        put_u32(&mut block, 4, 1);
        put_u64(&mut block, 8, payload_len as u64);
        block.extend_from_slice(index.schema.as_bytes());
        block.extend_from_slice(index.name.as_bytes());
        block.extend_from_slice(&(index.entries[0].0.len() as u32).to_le_bytes());
        block.extend_from_slice(&(index.entries[0].1.len() as u32).to_le_bytes());
        block.extend_from_slice(&index.entries[0].0);
        block.extend_from_slice(&index.entries[0].1[0].packed().to_le_bytes());
        let checksum = checksum_with_zeroed_field(&block, 16);
        put_u32(&mut block, 16, checksum);
        let page = decode_index_page(
            &block[..INDEX_BLOCK_HEADER_LEN],
            &block[INDEX_BLOCK_HEADER_LEN..],
        )
        .unwrap();
        assert!(page.first && page.last);
        assert_eq!(page.entries, index.entries);
    }

    #[test]
    fn routing_prefix_is_authenticated_without_reading_entry_payload() {
        let index = CheckpointIndex {
            spooled: None,
            schema: "events".into(),
            name: "incoming".into(),
            unique: false,
            entries: vec![
                (b"first".to_vec(), vec![ObjRef::from_parts(1, 1, 1)]),
                (b"last".to_vec(), vec![ObjRef::from_parts(1, 2, 1)]),
            ],
        };
        let block = encode_index_page(&index, 0..2, true, true).unwrap();
        let routing_len = index.schema.len()
            + index.name.len()
            + INDEX_ROUTING_HEADER_LEN
            + index.entries.first().unwrap().0.len()
            + index.entries.last().unwrap().0.len();
        let header = &block[..INDEX_BLOCK_HEADER_LEN];
        let routing = &block[INDEX_BLOCK_HEADER_LEN..INDEX_BLOCK_HEADER_LEN + routing_len];
        let page = decode_index_page_routing(header, routing).unwrap();
        assert!(page.routing_only);
        assert!(page.entries.is_empty());
        assert_eq!(page.posting_count, 2);

        let mut corrupt_routing = routing.to_vec();
        *corrupt_routing.last_mut().unwrap() ^= 1;
        assert!(decode_index_page_routing(header, &corrupt_routing)
            .err()
            .unwrap()
            .to_string()
            .contains("routing"));

        let mut corrupt_payload = block.clone();
        *corrupt_payload.last_mut().unwrap() ^= 1;
        assert!(decode_index_page_routing(
            &corrupt_payload[..INDEX_BLOCK_HEADER_LEN],
            &corrupt_payload[INDEX_BLOCK_HEADER_LEN..INDEX_BLOCK_HEADER_LEN + routing_len],
        )
        .is_ok());
        assert!(decode_index_page(
            &corrupt_payload[..INDEX_BLOCK_HEADER_LEN],
            &corrupt_payload[INDEX_BLOCK_HEADER_LEN..],
        )
        .err()
        .unwrap()
        .to_string()
        .contains("checksum"));
    }

    #[test]
    fn format_two_manifest_decodes_format_one_roots() {
        let mut legacy = Manifest {
            sequence: 3,
            checkpoint_lsn: 9,
            segment_len: 100,
            segment_checksum: 200,
            live_objects: 4,
            slot: 1,
            segment_slot: 1,
            delta_len: 0,
            delta_checksum: 0,
            has_record_root: true,
            has_index_root: true,
        }
        .encode();
        put_u16(&mut legacy, 4, 1);
        put_u32(&mut legacy, 36, 1);
        put_u64(&mut legacy, 52, 0);
        put_u32(&mut legacy, 60, 0);
        put_u32(&mut legacy, 48, 0);
        let checksum = checksum_with_zeroed_field(&legacy, 48);
        put_u32(&mut legacy, 48, checksum);

        let decoded = Manifest::decode(&legacy).unwrap();
        assert_eq!(decoded.sequence, 3);
        assert_eq!(decoded.slot, 1);
        assert_eq!(decoded.segment_slot, 1);
        assert_eq!(decoded.delta_len, 0);
        assert!(!decoded.has_record_root);
        assert!(!decoded.has_index_root);
    }

    #[test]
    fn segment_and_manifest_corruption_are_detected() {
        let manifest = Manifest {
            sequence: 1,
            checkpoint_lsn: 2,
            segment_len: 3,
            segment_checksum: 4,
            live_objects: 5,
            slot: 1,
            segment_slot: 1,
            delta_len: 0,
            delta_checksum: 0,
            has_record_root: true,
            has_index_root: true,
        };
        let mut bytes = manifest.encode();
        bytes[24] ^= 1;
        assert!(Manifest::decode(&bytes)
            .unwrap_err()
            .to_string()
            .contains("checksum"));
    }

    #[test]
    fn persisted_index_blocks_round_trip_and_have_independent_checksums() {
        let image = CheckpointImage {
            segment_spool: None,
            record_spool: None,
            sequence: 3,
            checkpoint_lsn: 7,
            metadata: CheckpointMetadata {
                collection_ids: Vec::new(),
                next_collection_id: 1,
                next_object_ids: Vec::new(),
                schemas: Vec::new(),
                compiled_schemas: Vec::new(),
                current_schema_versions: Vec::new(),
                scalar_indexes: Vec::new(),
                vector_indexes: Vec::new(),
            },
            records: Vec::new(),
            indexes: vec![CheckpointIndex {
                spooled: None,
                schema: "events".into(),
                name: "by_level".into(),
                unique: false,
                entries: vec![(
                    vec![1, 2, 3],
                    vec![ObjRef::from_parts(1, 1, 1), ObjRef::from_parts(1, 2, 1)],
                )],
            }],
            typed_segments: Vec::new(),
        };
        let encoded = encode_segment(&image).unwrap();
        let decoded = decode_segment(&encoded).unwrap();
        assert_eq!(decoded.indexes.len(), 1);
        assert_eq!(decoded.indexes[0].entries[0].1.len(), 2);

        let mut corrupted_root = encoded.clone();
        corrupted_root[SEGMENT_HEADER_LEN] ^= 0x20;
        let checksum = checksum_with_zeroed_field(&corrupted_root, 56);
        put_u32(&mut corrupted_root, 56, checksum);
        let error = decode_segment(&corrupted_root).unwrap_err();
        assert!(error.to_string().contains("root checksum"));

        let mut corrupted = encoded;
        let locator_len = get_u64(&corrupted, 72).unwrap() as usize;
        let last = corrupted.len() - locator_len - 1;
        corrupted[last] ^= 0x40;
        let checksum = checksum_with_zeroed_field(&corrupted, 56);
        put_u32(&mut corrupted, 56, checksum);
        let error = decode_segment(&corrupted).unwrap_err();
        assert!(error.to_string().contains("index block checksum"));
    }

    #[test]
    fn packed_typed_locator_round_trips_and_rejects_corruption() {
        let object_ref = ObjRef::from_parts(3, 7, 1);
        let now = chrono::Utc::now();
        let segment = TypedSegment {
            authoritative: true,
            collection_id: 3,
            schema_version: 1,
            object_refs: vec![object_ref],
            document_ids: vec!["event-7".into()],
            document_versions: vec![1],
            created_at: vec![now],
            updated_at: vec![now],
            columns: Vec::new(),
        }
        .encode()
        .unwrap();
        let encoded = encode_typed_locator(&[Arc::from(segment)]).unwrap();
        let locator = decode_typed_locator(Arc::from(encoded.clone())).unwrap();
        assert_eq!(locator.len(), 1);
        assert_eq!(locator.get(object_ref).unwrap(), Some((0, 0)));
        assert_eq!(locator.get(ObjRef::from_parts(3, 6, 1)).unwrap(), None);

        let first_page_payload =
            LOCATOR_HEADER_LEN + LOCATOR_DIRECTORY_LEN_V4 + LOCATOR_PAGE_HEADER_LEN;
        let filesystem = SimulatedFileSystem::new(149);
        let path = Path::new("lazy-locator.owl");
        let mut file = filesystem.create(path).unwrap();
        write_all_handle(file.as_mut(), &encoded).unwrap();
        file.sync().unwrap();
        let lazy = open_typed_locator(&filesystem, path, 0, encoded.len()).unwrap();
        assert_eq!(lazy.cached_page_stats().unwrap(), (0, 0));
        let file = filesystem.open(path).unwrap();
        file.write_at(
            &[encoded[first_page_payload] ^ 0x20],
            first_page_payload as u64,
        )
        .unwrap();
        assert!(lazy
            .get(object_ref)
            .err()
            .unwrap()
            .to_string()
            .contains("page checksum"));

        let mut corrupted_page = encoded.clone();
        corrupted_page[first_page_payload] ^= 0x20;
        assert!(decode_typed_locator(Arc::from(corrupted_page))
            .err()
            .unwrap()
            .to_string()
            .contains("page checksum"));

        let mut corrupted = encoded;
        *corrupted.last_mut().unwrap() ^= 0x40;
        assert!(decode_typed_locator(Arc::from(corrupted)).is_err());
    }

    #[test]
    fn spillable_locator_builder_matches_the_slice_codec_across_runs() {
        let now = chrono::Utc::now();
        let rows = 300usize;
        let object_refs = (1..=rows)
            .rev()
            .map(|object_id| ObjRef::from_parts(7, object_id as u32, 1))
            .collect::<Vec<_>>();
        let segment = TypedSegment {
            authoritative: true,
            collection_id: 7,
            schema_version: 1,
            object_refs,
            document_ids: (0..rows).map(|row| format!("event-{row:04}")).collect(),
            document_versions: vec![1; rows],
            created_at: vec![now; rows],
            updated_at: vec![now; rows],
            columns: Vec::new(),
        }
        .encode()
        .unwrap();
        let segments = vec![Arc::from(segment)];
        let expected = encode_typed_locator(&segments).unwrap();
        let filesystem = SimulatedFileSystem::new(151);
        let base = Path::new("spillable-locator.owl");
        let prepared = prepare_typed_locator(
            &filesystem,
            base,
            77,
            &ImageSegments { held: &segments, spooled: None },
        )
        .unwrap();
        assert_eq!(prepared.len(), expected.len());
        let pages_path = prepared.pages_path.clone();
        let journal_path = prepared.journal_path.clone();
        assert!(filesystem.exists(&journal_path));
        let output = Path::new("spillable-locator-output.owl");
        let mut file = filesystem.create(output).unwrap();
        let mut checksum = crc32fast::Hasher::new();
        prepared.write_to(file.as_mut(), &mut checksum).unwrap();
        file.sync().unwrap();
        drop(prepared);
        assert!(!filesystem.exists(&pages_path));
        assert!(!filesystem.exists(&journal_path));
        assert_eq!(
            read_file_range(&filesystem, output, 0, expected.len()).unwrap(),
            expected
        );
    }

    #[test]
    fn interrupted_locator_build_artifacts_are_reclaimed_from_the_journal() {
        let filesystem = SimulatedFileSystem::new(157);
        let base = Path::new("interrupted-locator.owl");
        let sequence = 91;
        let initial_runs = LOCATOR_SORT_MERGE_FAN_IN + 1;
        write_locator_build_journal(&filesystem, base, sequence, initial_runs).unwrap();

        let artifacts = [
            locator_temp_path(base, sequence, "run", 0),
            locator_temp_path(base, sequence, "run", initial_runs - 1),
            locator_temp_path(base, sequence, "merge-0", 0),
            locator_temp_path(base, sequence, "merge-0", 1),
            locator_temp_path(base, sequence, "merge-1", 0),
            locator_temp_path(base, sequence, "pages", 0),
        ];
        for artifact in &artifacts {
            filesystem.create(artifact).unwrap().sync().unwrap();
        }

        cleanup_typed_locator_spools(&filesystem, base).unwrap();
        assert!(!filesystem.exists(&locator_journal_path(base)));
        for artifact in artifacts {
            assert!(!filesystem.exists(&artifact));
        }
    }
    /// Index entries sorted through runs on disk come out as the very
    /// pages the entries held in memory would be written as, and the
    /// working files are gone once the pages are.
    #[test]
    fn index_entries_sorted_on_disk_make_the_same_pages() {
        use crate::simulation::RealFileSystem;
        let directory = tempfile::TempDir::new().unwrap();
        let filesystem: Arc<dyn FileSystem> = Arc::new(RealFileSystem::new());
        let identities = vec![
            ("orders".to_string(), "by_status".to_string(), false),
            ("orders".to_string(), "by_id".to_string(), true),
            ("empty".to_string(), "by_nothing".to_string(), false),
            ("people".to_string(), "by_name".to_string(), false),
        ];
        // Entries in no order at all, with repeats, and far more than one
        // run or one page holds.
        let mut entries = Vec::new();
        for row in 0..20_000u64 {
            let scrambled = row.wrapping_mul(2_654_435_761) % 20_000;
            entries.push((0usize, format!("status-{}", scrambled % 7).into_bytes(), ObjRef::new(scrambled + 1)));
            entries.push((1usize, format!("id-{scrambled:08}").into_bytes(), ObjRef::new(scrambled + 1)));
            entries.push((3usize, format!("name-{}", scrambled % 3_000).into_bytes(), ObjRef::new(scrambled + 1)));
            if row % 100 == 0 {
                // The same entry twice counts once.
                entries.push((3usize, format!("name-{}", scrambled % 3_000).into_bytes(), ObjRef::new(scrambled + 1)));
            }
        }
        let mut sorter = IndexSorter::new(
            filesystem.clone(),
            directory.path().join("sort"),
            identities.clone(),
        )
        .unwrap();
        sorter.run_bytes = 64 << 10;
        for (index, key, object_ref) in &entries {
            sorter.push(*index, key, *object_ref).unwrap();
        }
        assert!(sorter.runs.len() > 5, "{} runs", sorter.runs.len());
        let sorted = sorter.finish().unwrap();
        assert_eq!(sorted.len(), identities.len());

        for (number, (schema, name, unique)) in identities.iter().enumerate() {
            let mut held = BTreeMap::<Vec<u8>, Vec<ObjRef>>::new();
            for (index, key, object_ref) in &entries {
                if *index == number {
                    held.entry(key.clone()).or_default().push(*object_ref);
                }
            }
            let mut held: Vec<(Vec<u8>, Vec<ObjRef>)> = held.into_iter().collect();
            for (_, postings) in &mut held {
                postings.sort_unstable();
                postings.dedup();
            }
            let held = CheckpointIndex {
                schema: schema.clone(),
                name: name.clone(),
                unique: *unique,
                entries: held,
                spooled: None,
            };
            let ranges = plan_index_pages(&held).unwrap();
            let spooled = sorted[number].spooled.as_ref().unwrap();
            assert_eq!(sorted[number].schema, *schema);
            assert_eq!(spooled.pages.len(), ranges.len(), "{schema}.{name}");
            let last = ranges.len() - 1;
            for (page, range) in ranges.into_iter().enumerate() {
                let expected = encode_index_page(&held, range.clone(), page == 0, page == last).unwrap();
                let described = &spooled.pages[page];
                let file = spooled.file.file.as_ref().unwrap();
                let found = read_exact_at(file.as_ref(), described.offset as usize, described.len).unwrap();
                assert!(found == expected, "{schema}.{name} page {page}");
                assert_eq!(described.first_key, held.entries[range.clone()].first().map(|entry| entry.0.clone()));
                assert_eq!(described.last_key, held.entries[range].last().map(|entry| entry.0.clone()));
            }
        }
        // A unique index with a key twice is refused.
        let mut twice = IndexSorter::new(filesystem.clone(), directory.path().join("twice"), identities.clone()).unwrap();
        twice.push(1, b"id-1", ObjRef::new(1)).unwrap();
        twice.push(1, b"id-1", ObjRef::new(2)).unwrap();
        assert!(twice.finish().is_err());

        drop(sorted);
        let left: Vec<_> = std::fs::read_dir(directory.path()).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        assert!(left.is_empty(), "working files left behind: {left:?}");
    }

}
