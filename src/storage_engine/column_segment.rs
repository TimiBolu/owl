use super::record::{decode_dynamic, encode_dynamic};
use super::{CompiledSchema, ObjRef};
use crate::document::{Document, Value};
use crate::error::{OQLError, OQLResult};
use crate::schema::{FieldType, Schema};
use chrono::{DateTime, TimeZone, Utc};
use std::sync::Arc;

const MAGIC: [u8; 4] = *b"OWLC";
const VERSION_V1: u16 = 1;
const VERSION_V2: u16 = 2;
const VERSION_V3: u16 = 3;
const VERSION_V4: u16 = 4;
const VERSION_V5: u16 = 5;
/// A segment with a blob column. One without is written as version 5.
const VERSION_V6: u16 = 6;
/// From version 5, the rows of a segment are written in blocks of this many,
/// each decoded on its own. A multiple of eight, so that a block's bitmaps
/// are whole bytes of the segment's.
const BLOCK_ROWS: usize = 256;
/// The lookup prefix is checksummed in pieces of this size, so that one row's
/// id can be read without the others.
const PAGE_BYTES: usize = 4096;
const HEADER_LEN: usize = 64;
const COLUMN_HEADER_LEN: usize = 48;
const MAX_ROWS: usize = 65_536;

const KIND_STRING: u8 = 1;
const KIND_INTEGER: u8 = 2;
const KIND_FLOAT: u8 = 3;
const KIND_BOOLEAN: u8 = 4;
const KIND_DATETIME: u8 = 5;
const KIND_REFERENCE: u8 = 6;
/// In memory only: see [`ColumnValues::Vectors`].
const KIND_VECTOR: u8 = 7;
/// A value of any shape, in the encoding records use.
const KIND_BLOB: u8 = 8;
const FLAG_INTEGER_STATS: u8 = 1;
const FLAG_VALUES_LZ4: u8 = 1 << 1;
const FLAG_AUXILIARY_LZ4: u8 = 1 << 2;
/// On a blob column: some value in it holds a reference.
const FLAG_HOLDS_REFERENCES: u8 = 1 << 3;
const COMPRESSION_MIN_BYTES: usize = 256;
const MAX_TYPED_COLUMN_BYTES: usize = 1 << 30;

/// One immutable, schema-version-specific columnar row group.
///
/// The `authoritative` bit is deliberately persisted rather than inferred
/// from the absence of a row record. Authoritative segments contain every
/// logical field in their compiled schema and can reconstruct exact documents;
/// accelerator segments may omit field kinds without a typed codec.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TypedSegment {
    pub authoritative: bool,
    pub collection_id: u16,
    pub schema_version: u32,
    pub object_refs: Vec<ObjRef>,
    pub document_ids: Vec<String>,
    pub document_versions: Vec<u64>,
    pub created_at: Vec<DateTime<Utc>>,
    pub updated_at: Vec<DateTime<Utc>>,
    pub columns: Vec<TypedColumn>,
}

/// Fixed-size metadata needed to discover a typed row group without reading
/// its identity arrays or column payloads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TypedSegmentDescriptor {
    pub format_version: u16,
    pub authoritative: bool,
    pub collection_id: u16,
    pub schema_version: u32,
    pub row_count: usize,
    pub column_count: usize,
    pub lookup_len: usize,
    pub identity_len: usize,
    pub lookup_checksum: Option<u32>,
    pub encoded_len: usize,
}

/// Compact, independently checksummed identity prefix for one immutable row
/// group. It keeps IDs in the persisted byte array and performs no per-row
/// `String` or map allocation.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) struct TypedSegmentIdentity {
    pub descriptor: TypedSegmentDescriptor,
    bytes: Arc<[u8]>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct TypedColumn {
    pub field_id: u16,
    pub presence: Vec<u8>,
    pub nulls: Vec<u8>,
    pub values: ColumnValues,
    pub integer_min: Option<i64>,
    pub integer_max: Option<i64>,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum ColumnValues {
    Strings { offsets: Vec<u32>, bytes: Vec<u8> },
    Integers(Vec<i64>),
    Floats(Vec<f64>),
    Booleans(Vec<u8>),
    DateTimes(Vec<DateTime<Utc>>),
    References(Vec<ObjRef>),
    /// One vector after another, each `dimension` numbers long. Made of
    /// rows held in memory, to be searched; a segment on disk does not
    /// hold one, and a vector there stays in its row's record.
    Vectors { dimension: usize, values: Vec<f32> },
    /// One encoded value per row, for a field with no column form of its
    /// own: an object, a list, a vector or a point. `references` is true
    /// when a value may hold one, which the schema does not always say.
    Blobs {
        offsets: Vec<u32>,
        bytes: Vec<u8>,
        references: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum TypedCell<'a> {
    Vector(&'a [f32]),
    Missing,
    Null,
    String(&'a str),
    Integer(i64),
    Float(f64),
    Boolean(bool),
    DateTime(DateTime<Utc>),
    Reference(ObjRef),
    Blob(&'a [u8]),
}

impl TypedSegment {
    pub(crate) fn descriptor(header: &[u8]) -> OQLResult<TypedSegmentDescriptor> {
        if header.len() < HEADER_LEN || header[0..4] != MAGIC {
            return Err(storage_error("invalid typed segment header"));
        }
        let version = get_u16(header, 4)?;
        if !matches!(version, VERSION_V1 | VERSION_V2 | VERSION_V3 | VERSION_V4 | VERSION_V5 | VERSION_V6)
            || get_u16(header, 6)? as usize != HEADER_LEN
        {
            return Err(storage_error("unsupported typed segment format"));
        }
        let authoritative = if version >= VERSION_V2 {
            match header[36] {
                0 => false,
                1 => true,
                _ => return Err(storage_error("typed segment flags are invalid")),
            }
        } else {
            false
        };
        let row_count = get_u32(header, 16)? as usize;
        let ids_len = get_u32(header, 20)? as usize;
        let body_len = usize::try_from(get_u64(header, 24)?)
            .map_err(|_| storage_error("typed segment length overflows this platform"))?;
        let identity_len = row_count
            .checked_mul(40)
            .and_then(|length| length.checked_add((row_count + 1) * 4))
            .and_then(|length| length.checked_add(ids_len))
            .ok_or_else(|| storage_error("typed segment metadata length overflow"))?;
        let lookup_len = if version >= VERSION_V4 {
            let encoded_lookup_len = get_u32(header, 44)? as usize;
            let expected_lookup_len = row_count
                .checked_mul(8)
                .and_then(|length| length.checked_add((row_count + 1) * 4))
                .and_then(|length| length.checked_add(ids_len))
                .ok_or_else(|| storage_error("typed segment lookup length overflow"))?;
            if encoded_lookup_len != expected_lookup_len {
                return Err(storage_error("typed segment lookup length is invalid"));
            }
            encoded_lookup_len
        } else {
            identity_len
        };
        let encoded_len = HEADER_LEN
            .checked_add(body_len)
            .ok_or_else(|| storage_error("typed segment length overflow"))?;
        if row_count > MAX_ROWS || identity_len > body_len {
            return Err(storage_error(
                "typed segment length or row count is invalid",
            ));
        }
        Ok(TypedSegmentDescriptor {
            format_version: version,
            authoritative,
            collection_id: get_u16(header, 8)?,
            schema_version: get_u32(header, 12)?,
            row_count,
            column_count: get_u16(header, 10)? as usize,
            lookup_len,
            identity_len,
            lookup_checksum: (version >= VERSION_V3)
                .then(|| get_u32(header, 40))
                .transpose()?,
            encoded_len,
        })
    }

    #[cfg(test)]
    pub(crate) fn build(
        compiled: &CompiledSchema,
        schema: &Schema,
        rows: &[(ObjRef, Arc<Document>)],
    ) -> OQLResult<Self> {
        let rows = rows
            .iter()
            .map(|(object_ref, document)| SegmentRow::Document(*object_ref, document.as_ref()))
            .collect::<Vec<_>>();
        Self::build_from(compiled, schema, &rows)
    }

    /// Build a segment from rows, each given as a document or as a row of
    /// a segment that holds it. A row of a segment has its cells copied
    /// from that segment's columns, with no document made of it between.
    /// The result is the segment [`Self::build`] makes of the same rows as
    /// documents. A field with no column form gets a blob column, so that
    /// the segment holds the whole of its rows.
    pub(crate) fn build_from(
        compiled: &CompiledSchema,
        schema: &Schema,
        rows: &[SegmentRow<'_>],
    ) -> OQLResult<Self> {
        if rows.len() > MAX_ROWS {
            return Err(storage_error("typed segment exceeds its row limit"));
        }
        let mut segment = Self {
            authoritative: false,
            collection_id: compiled.collection_id,
            schema_version: compiled.version,
            object_refs: Vec::with_capacity(rows.len()),
            document_ids: Vec::with_capacity(rows.len()),
            document_versions: Vec::with_capacity(rows.len()),
            created_at: Vec::with_capacity(rows.len()),
            updated_at: Vec::with_capacity(rows.len()),
            columns: Vec::new(),
        };
        for row in rows {
            match row {
                SegmentRow::Document(object_ref, document) => {
                    if object_ref.collection_id() != compiled.collection_id
                        || document.schema != compiled.name
                    {
                        return Err(storage_error(
                            "typed segment row conflicts with its compiled schema",
                        ));
                    }
                    segment.object_refs.push(*object_ref);
                    segment.document_ids.push(document.id.clone());
                    segment.document_versions.push(document.version);
                    segment.created_at.push(document.created_at);
                    segment.updated_at.push(document.updated_at);
                }
                SegmentRow::Stored(stored, at) => {
                    // Only a segment that holds every field of the same
                    // version of the schema says all there is to say of
                    // its rows.
                    if !stored.authoritative
                        || stored.collection_id != compiled.collection_id
                        || stored.schema_version != compiled.version
                        || *at >= stored.row_count()
                    {
                        return Err(storage_error(
                            "typed segment row conflicts with its compiled schema",
                        ));
                    }
                    segment.object_refs.push(stored.object_refs[*at]);
                    segment.document_ids.push(stored.document_ids[*at].clone());
                    segment.document_versions.push(stored.document_versions[*at]);
                    segment.created_at.push(stored.created_at[*at]);
                    segment.updated_at.push(stored.updated_at[*at]);
                }
            }
        }

        for field in &compiled.fields {
            let Some(field_type) = schema.fields.get(&field.name) else {
                continue;
            };
            let kind = column_kind(field_type).unwrap_or(KIND_BLOB);
            // Distributed references need a wider physical representation than
            // the single-node ObjRef column. The typed segment is only an
            // accelerator, so omit this field instead of making checkpoint
            // publication fail or silently narrowing the reference.
            if kind == KIND_REFERENCE
                && rows.iter().any(|row| match row {
                    SegmentRow::Document(_, document) => matches!(
                        document.fields.get(&field.name),
                        Some(Value::GlobalReference(_))
                    ),
                    SegmentRow::Stored(..) => false,
                })
            {
                continue;
            }
            segment
                .columns
                .push(build_column(field.id, &field.name, kind, rows)?);
        }
        segment.columns.sort_by_key(|column| column.field_id);
        segment.authoritative = segment.columns.len() == compiled.fields.len();
        Ok(segment)
    }

    /// [`Self::build_from`], as as many segments, in the order of the
    /// rows, as it takes for none to hold more than `blob_limit` bytes of
    /// blob values. A segment is read whole by a scan, and a column has a
    /// size it cannot pass. A single row is never split.
    pub(crate) fn build_within(
        compiled: &CompiledSchema,
        schema: &Schema,
        rows: &[SegmentRow<'_>],
        blob_limit: usize,
    ) -> OQLResult<Vec<Self>> {
        let segment = Self::build_from(compiled, schema, rows)?;
        let blob_bytes: usize = segment
            .columns
            .iter()
            .map(|column| match &column.values {
                ColumnValues::Blobs { bytes, .. } => bytes.len(),
                _ => 0,
            })
            .sum();
        if blob_bytes <= blob_limit || rows.len() < 2 {
            return Ok(vec![segment]);
        }
        drop(segment);
        let (front, back) = rows.split_at(rows.len() / 2);
        let mut segments = Self::build_within(compiled, schema, front, blob_limit)?;
        segments.extend(Self::build_within(compiled, schema, back, blob_limit)?);
        Ok(segments)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn decode_identity(
        descriptor: TypedSegmentDescriptor,
        bytes: Arc<[u8]>,
    ) -> OQLResult<TypedSegmentIdentity> {
        Self::decode_identity_inner(descriptor, bytes, true)
    }

    pub(crate) fn open_identity(
        descriptor: TypedSegmentDescriptor,
        bytes: Arc<[u8]>,
    ) -> OQLResult<TypedSegmentIdentity> {
        Self::decode_identity_inner(descriptor, bytes, false)
    }

    fn decode_identity_inner(
        descriptor: TypedSegmentDescriptor,
        bytes: Arc<[u8]>,
        audit: bool,
    ) -> OQLResult<TypedSegmentIdentity> {
        if bytes.len() != descriptor.lookup_len {
            return Err(storage_error("typed segment lookup prefix is truncated"));
        }
        let Some(expected_checksum) = descriptor.lookup_checksum else {
            return Err(storage_error(
                "typed segment format has no independent lookup checksum",
            ));
        };
        if crc32fast::hash(&bytes) != expected_checksum {
            return Err(storage_error("typed segment lookup checksum mismatch"));
        }
        let identity = TypedSegmentIdentity { descriptor, bytes };
        if audit {
            identity.validate()?;
        }
        Ok(identity)
    }

    pub(crate) fn row_count(&self) -> usize {
        self.object_refs.len()
    }

    /// The column of a field that a query can read. A blob column is not
    /// one: its values are read by decoding their rows.
    pub(crate) fn column(&self, field_id: u16) -> Option<&TypedColumn> {
        self.any_column(field_id)
            .filter(|column| !matches!(column.values, ColumnValues::Blobs { .. }))
    }

    /// The column of a field, of whatever kind.
    pub(crate) fn any_column(&self, field_id: u16) -> Option<&TypedColumn> {
        self.columns
            .binary_search_by_key(&field_id, |column| column.field_id)
            .ok()
            .map(|index| &self.columns[index])
    }

    pub(crate) fn encode(&self) -> OQLResult<Vec<u8>> {
        self.validate()?;
        let row_count = self.row_count();
        let mut ids = Vec::new();
        let mut id_offsets = Vec::with_capacity(row_count + 1);
        id_offsets.push(0u32);
        for id in &self.document_ids {
            ids.extend_from_slice(id.as_bytes());
            id_offsets.push(as_u32(ids.len(), "typed segment document IDs")?);
        }

        let mut body = Vec::new();
        for object_ref in &self.object_refs {
            body.extend_from_slice(&object_ref.packed().to_le_bytes());
        }
        for offset in &id_offsets {
            body.extend_from_slice(&offset.to_le_bytes());
        }
        body.extend_from_slice(&ids);
        let lookup_len = body.len();

        let mut blocks = Vec::new();
        let mut table = Vec::new();
        for start in (0..row_count).step_by(BLOCK_ROWS) {
            let end = (start + BLOCK_ROWS).min(row_count);
            let block_start = blocks.len();
            for version in &self.document_versions[start..end] {
                blocks.extend_from_slice(&version.to_le_bytes());
            }
            for timestamp in &self.created_at[start..end] {
                encode_timestamp(*timestamp, &mut blocks);
            }
            for timestamp in &self.updated_at[start..end] {
                encode_timestamp(*timestamp, &mut blocks);
            }
            for column in &self.columns {
                encode_column(&column.slice(start, end)?, end - start, &mut blocks)?;
            }
            let block = &blocks[block_start..];
            table.extend_from_slice(&as_u32(block.len(), "typed segment block")?.to_le_bytes());
            table.extend_from_slice(&crc32fast::hash(block).to_le_bytes());
        }
        let mut directory = Vec::new();
        for page in body.chunks(PAGE_BYTES) {
            directory.extend_from_slice(&crc32fast::hash(page).to_le_bytes());
        }
        directory.extend_from_slice(&table);
        let directory_checksum = crc32fast::hash(&directory);
        body.extend_from_slice(&directory);
        body.extend_from_slice(&directory_checksum.to_le_bytes());
        body.extend_from_slice(&blocks);

        let mut header = [0u8; HEADER_LEN];
        header[0..4].copy_from_slice(&MAGIC);
        let blobs = self
            .columns
            .iter()
            .any(|column| column.values.kind() == KIND_BLOB);
        put_u16(&mut header, 4, if blobs { VERSION_V6 } else { VERSION_V5 });
        put_u16(&mut header, 6, HEADER_LEN as u16);
        put_u16(&mut header, 8, self.collection_id);
        put_u16(
            &mut header,
            10,
            as_u16(self.columns.len(), "typed segment columns")?,
        );
        put_u32(&mut header, 12, self.schema_version);
        put_u32(&mut header, 16, as_u32(row_count, "typed segment rows")?);
        put_u32(&mut header, 20, as_u32(ids.len(), "typed segment IDs")?);
        put_u64(&mut header, 24, body.len() as u64);
        put_u32(&mut header, 32, crc32fast::hash(&body));
        header[36] = u8::from(self.authoritative);
        put_u32(&mut header, 40, crc32fast::hash(&body[..lookup_len]));
        put_u32(
            &mut header,
            44,
            as_u32(lookup_len, "typed segment lookup prefix")?,
        );
        let mut encoded = Vec::with_capacity(HEADER_LEN + body.len());
        encoded.extend_from_slice(&header);
        encoded.extend_from_slice(&body);
        Ok(encoded)
    }

    pub(crate) fn decode(encoded: &[u8]) -> OQLResult<Self> {
        let descriptor = Self::descriptor(encoded)?;
        let authoritative = descriptor.authoritative;
        let collection_id = descriptor.collection_id;
        let column_count = descriptor.column_count;
        let schema_version = descriptor.schema_version;
        let row_count = descriptor.row_count;
        let ids_len = get_u32(encoded, 20)? as usize;
        let body = &encoded[HEADER_LEN..];
        if descriptor.encoded_len != encoded.len()
            || crc32fast::hash(body) != get_u32(encoded, 32)?
            || descriptor
                .lookup_checksum
                .is_some_and(|checksum| checksum != crc32fast::hash(&body[..descriptor.lookup_len]))
        {
            return Err(storage_error(
                "typed segment length, row count, or checksum is invalid",
            ));
        }
        let fixed = descriptor.identity_len;
        if descriptor.format_version >= VERSION_V5 {
            return Self::decode_blocked(descriptor, body);
        }
        if fixed > body.len() {
            return Err(storage_error("typed segment metadata is truncated"));
        }
        let mut cursor = 0;
        let object_refs = read_u64_array(body, &mut cursor, row_count)?
            .into_iter()
            .map(ObjRef::new)
            .collect();
        let (offsets, id_bytes, document_versions, created_at, updated_at) =
            if descriptor.format_version >= VERSION_V4 {
                let offsets = read_u32_array(body, &mut cursor, row_count + 1)?;
                let id_bytes = take(body, &mut cursor, ids_len)?;
                let document_versions = read_u64_array(body, &mut cursor, row_count)?;
                let created_at = read_datetime_array(body, &mut cursor, row_count)?;
                let updated_at = read_datetime_array(body, &mut cursor, row_count)?;
                (offsets, id_bytes, document_versions, created_at, updated_at)
            } else {
                let document_versions = read_u64_array(body, &mut cursor, row_count)?;
                let created_at = read_datetime_array(body, &mut cursor, row_count)?;
                let updated_at = read_datetime_array(body, &mut cursor, row_count)?;
                let offsets = read_u32_array(body, &mut cursor, row_count + 1)?;
                let id_bytes = take(body, &mut cursor, ids_len)?;
                (offsets, id_bytes, document_versions, created_at, updated_at)
            };
        let document_ids = decode_strings(&offsets, id_bytes, row_count)?;
        let mut columns = Vec::with_capacity(column_count);
        for _ in 0..column_count {
            columns.push(decode_column(body, &mut cursor, row_count, true)?);
        }
        if cursor != body.len() {
            return Err(storage_error("typed segment has trailing bytes"));
        }
        let segment = Self {
            authoritative,
            collection_id,
            schema_version,
            object_refs,
            document_ids,
            document_versions,
            created_at,
            updated_at,
            columns,
        };
        segment.validate()?;
        Ok(segment)
    }

    /// The rest of [`Self::decode`] for a segment written in blocks, whose
    /// whole body has been checked against its checksum.
    fn decode_blocked(descriptor: TypedSegmentDescriptor, body: &[u8]) -> OQLResult<Self> {
        let rows = descriptor.row_count;
        let mut cursor = 0;
        let object_refs = read_u64_array(body, &mut cursor, rows)?
            .into_iter()
            .map(ObjRef::new)
            .collect();
        let offsets = read_u32_array(body, &mut cursor, rows + 1)?;
        let ids_len = descriptor
            .lookup_len
            .checked_sub(cursor)
            .ok_or_else(|| storage_error("typed segment lookup length is invalid"))?;
        let document_ids = decode_strings(&offsets, take(body, &mut cursor, ids_len)?, rows)?;
        let directory = take(body, &mut cursor, directory_len(&descriptor))?;
        let lengths = block_table(&descriptor, directory)?;
        let mut segment = Self {
            authoritative: descriptor.authoritative,
            collection_id: descriptor.collection_id,
            schema_version: descriptor.schema_version,
            object_refs,
            document_ids,
            document_versions: Vec::with_capacity(rows),
            created_at: Vec::with_capacity(rows),
            updated_at: Vec::with_capacity(rows),
            columns: Vec::new(),
        };
        for (block, (length, _)) in lengths.into_iter().enumerate() {
            let in_block = BLOCK_ROWS.min(rows - block * BLOCK_ROWS);
            let bytes = take(body, &mut cursor, length)?;
            segment.append_block(bytes, in_block, descriptor.column_count)?;
        }
        if cursor != body.len() {
            return Err(storage_error("typed segment has trailing bytes"));
        }
        segment.validate()?;
        Ok(segment)
    }

    /// Add the versions, times and cells of one block of `rows` rows.
    fn append_block(&mut self, bytes: &[u8], rows: usize, column_count: usize) -> OQLResult<()> {
        let mut cursor = 0;
        let first = self.document_versions.is_empty();
        self.document_versions
            .extend(read_u64_array(bytes, &mut cursor, rows)?);
        self.created_at
            .extend(read_datetime_array(bytes, &mut cursor, rows)?);
        self.updated_at
            .extend(read_datetime_array(bytes, &mut cursor, rows)?);
        for number in 0..column_count {
            // The block these bytes are in has been checked whole.
            let column = decode_column(bytes, &mut cursor, rows, false)?;
            if first {
                let mut column = column;
                column.reserve(self.document_versions.capacity());
                self.columns.push(column);
            } else {
                self.columns
                    .get_mut(number)
                    .ok_or_else(|| storage_error("typed segment blocks disagree on their columns"))?
                    .append(column)?;
            }
        }
        if cursor != bytes.len() {
            return Err(storage_error("typed segment block has trailing bytes"));
        }
        Ok(())
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn decode_all(mut encoded: &[u8]) -> OQLResult<Vec<Self>> {
        let mut segments = Vec::new();
        while !encoded.is_empty() {
            let descriptor = Self::descriptor(encoded)?;
            let length = descriptor.encoded_len;
            if length > encoded.len() {
                return Err(storage_error("typed segment region length is invalid"));
            }
            segments.push(Self::decode(&encoded[..length])?);
            encoded = &encoded[length..];
        }
        Ok(segments)
    }

    fn validate(&self) -> OQLResult<()> {
        let rows = self.row_count();
        if rows > MAX_ROWS
            || self.document_ids.len() != rows
            || self.document_versions.len() != rows
            || self.created_at.len() != rows
            || self.updated_at.len() != rows
            || self
                .object_refs
                .iter()
                .any(|object_ref| object_ref.collection_id() != self.collection_id)
        {
            return Err(storage_error("typed segment row arrays are inconsistent"));
        }
        let bitmap_len = rows.div_ceil(8);
        let mut previous = None;
        for column in &self.columns {
            if previous.is_some_and(|field_id| field_id >= column.field_id)
                || column.presence.len() != bitmap_len
                || column.nulls.len() != bitmap_len
            {
                return Err(storage_error(
                    "typed segment column directory is inconsistent",
                ));
            }
            for index in 0..rows {
                if bit(&column.nulls, index) && !bit(&column.presence, index) {
                    return Err(storage_error(
                        "typed segment null bitmap marks a missing value",
                    ));
                }
            }
            column.values.validate(rows)?;
            previous = Some(column.field_id);
        }
        Ok(())
    }

    pub(crate) fn decode_document(
        &self,
        row: usize,
        compiled: &CompiledSchema,
    ) -> OQLResult<Document> {
        self.decode_document_reading(row, compiled, None)
    }

    /// Whether a segment with this header is encoded the way segments are
    /// written now, and so can be copied into a new checkpoint as it is.
    pub(crate) fn written_as_now(descriptor: &TypedSegmentDescriptor) -> bool {
        descriptor.format_version >= VERSION_V4
    }

    /// Whether a segment with this header has a blob column: its rows have
    /// fields that are read only by decoding them.
    pub(crate) fn has_blob_columns(descriptor: &TypedSegmentDescriptor) -> bool {
        descriptor.format_version >= VERSION_V6
    }

    /// [`Self::decode_document`], building only the fields in `wanted`.
    pub(crate) fn decode_document_reading(
        &self,
        row: usize,
        compiled: &CompiledSchema,
        wanted: Option<&std::collections::HashSet<String>>,
    ) -> OQLResult<Document> {
        if !self.authoritative
            || row >= self.row_count()
            || compiled.collection_id != self.collection_id
            || compiled.version != self.schema_version
            || compiled.fields.len() != self.columns.len()
        {
            return Err(storage_error(
                "typed segment cannot authoritatively reconstruct this row",
            ));
        }
        let mut fields = crate::document::Fields::with_capacity_and_hasher(compiled.fields.len(), Default::default());
        for field in &compiled.fields {
            if wanted.is_some_and(|wanted| !wanted.contains(&field.name)) {
                continue;
            }
            let column = self
                .any_column(field.id)
                .ok_or_else(|| storage_error("authoritative typed segment is missing a field"))?;
            let value = match column.cell(row)? {
                TypedCell::Missing => continue,
                TypedCell::Null => Value::Null,
                TypedCell::String(value) => Value::String(value.to_owned().into()),
                TypedCell::Integer(value) => Value::Integer(value),
                TypedCell::Float(value) => Value::Float(value),
                TypedCell::Boolean(value) => Value::Boolean(value),
                TypedCell::DateTime(value) => Value::DateTime(value),
                TypedCell::Reference(value) => Value::Reference(value),
                TypedCell::Vector(numbers) => Value::Vector(numbers.to_vec()),
                TypedCell::Blob(bytes) => {
                    let mut cursor = 0;
                    let value = decode_dynamic(bytes, &mut cursor, 0)?;
                    if cursor != bytes.len() {
                        return Err(storage_error("typed blob value has trailing bytes"));
                    }
                    value
                }
            };
            fields.insert(field.name.clone(), value);
        }
        Ok(Document {
            id: self.document_ids[row].clone(),
            schema: compiled.name.clone(),
            fields,
            created_at: self.created_at[row],
            updated_at: self.updated_at[row],
            version: self.document_versions[row],
        })
    }

    pub(crate) fn matches_schema(&self, compiled: &CompiledSchema, schema: &Schema) -> bool {
        if compiled.collection_id != self.collection_id
            || compiled.version != self.schema_version
            || (self.authoritative && self.columns.len() != compiled.fields.len())
        {
            return false;
        }
        self.columns.iter().all(|column| {
            compiled
                .fields
                .iter()
                .find(|field| field.id == column.field_id)
                .and_then(|field| schema.fields.get(&field.name))
                .map(|field_type| column_kind(field_type).unwrap_or(KIND_BLOB))
                == Some(column.values.kind())
        })
    }
}

impl TypedSegmentIdentity {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn object_ref(&self, row: usize) -> OQLResult<ObjRef> {
        if row >= self.descriptor.row_count {
            return Err(storage_error("typed identity row is out of bounds"));
        }
        Ok(ObjRef::new(get_u64(&self.bytes, row * 8)?))
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn document_id(&self, row: usize) -> OQLResult<&str> {
        if row >= self.descriptor.row_count {
            return Err(storage_error("typed identity row is out of bounds"));
        }
        let offsets_start = if self.descriptor.format_version >= VERSION_V4 {
            self.descriptor.row_count * 8
        } else {
            self.descriptor.row_count * 40
        };
        let ids_start = offsets_start + (self.descriptor.row_count + 1) * 4;
        let start = get_u32(&self.bytes, offsets_start + row * 4)? as usize;
        let end = get_u32(&self.bytes, offsets_start + (row + 1) * 4)? as usize;
        let bytes = self
            .bytes
            .get(ids_start + start..ids_start + end)
            .ok_or_else(|| storage_error("typed identity ID offset is invalid"))?;
        std::str::from_utf8(bytes)
            .map_err(|_| storage_error("typed identity document ID is not UTF-8"))
    }

    pub(crate) fn find_document_id(&self, id: &str) -> OQLResult<Option<usize>> {
        let mut low = 0usize;
        let mut high = self.descriptor.row_count;
        while low < high {
            let middle = low + (high - low) / 2;
            match self.document_id(middle)?.cmp(id) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return Ok(Some(middle)),
            }
        }
        Ok(None)
    }

    pub(crate) fn document_version(&self, row: usize) -> OQLResult<u64> {
        if !self.has_row_metadata() {
            return Err(storage_error(
                "typed lookup prefix does not contain row metadata",
            ));
        }
        if row >= self.descriptor.row_count {
            return Err(storage_error("typed identity row is out of bounds"));
        }
        get_u64(&self.bytes, self.descriptor.row_count * 8 + row * 8)
    }

    pub(crate) fn created_at(&self, row: usize) -> OQLResult<DateTime<Utc>> {
        if !self.has_row_metadata() {
            return Err(storage_error(
                "typed lookup prefix does not contain row metadata",
            ));
        }
        if row >= self.descriptor.row_count {
            return Err(storage_error("typed identity row is out of bounds"));
        }
        decode_timestamp_at(&self.bytes, self.descriptor.row_count * 16 + row * 12)
    }

    pub(crate) fn updated_at(&self, row: usize) -> OQLResult<DateTime<Utc>> {
        if !self.has_row_metadata() {
            return Err(storage_error(
                "typed lookup prefix does not contain row metadata",
            ));
        }
        if row >= self.descriptor.row_count {
            return Err(storage_error("typed identity row is out of bounds"));
        }
        decode_timestamp_at(&self.bytes, self.descriptor.row_count * 28 + row * 12)
    }

    pub(crate) fn has_row_metadata(&self) -> bool {
        self.descriptor.format_version < VERSION_V4
    }

    #[cfg_attr(not(test), allow(dead_code))]
    fn validate(&self) -> OQLResult<()> {
        let mut previous_id = None;
        for row in 0..self.descriptor.row_count {
            let object_ref = self.object_ref(row)?;
            if object_ref.is_null() || object_ref.collection_id() != self.descriptor.collection_id {
                return Err(storage_error(
                    "typed identity object reference conflicts with its descriptor",
                ));
            }
            let id = self.document_id(row)?;
            if id.is_empty() || previous_id.is_some_and(|previous| previous >= id) {
                return Err(storage_error(
                    "typed identity document IDs are not strictly ordered",
                ));
            }
            previous_id = Some(id);
        }
        Ok(())
    }
}

fn decode_timestamp_at(bytes: &[u8], offset: usize) -> OQLResult<DateTime<Utc>> {
    let seconds = i64::from_le_bytes(
        bytes
            .get(offset..offset + 8)
            .ok_or_else(|| storage_error("typed identity timestamp is truncated"))?
            .try_into()
            .unwrap(),
    );
    let nanos = get_u32(bytes, offset + 8)?;
    Utc.timestamp_opt(seconds, nanos)
        .single()
        .ok_or_else(|| storage_error("typed identity timestamp is invalid"))
}

impl TypedColumn {
    /// Whether every row holds a value: none is missing and none is null.
    pub(crate) fn is_full(&self) -> bool {
        let rows = self.values.len();
        self.nulls.iter().all(|byte| *byte == 0)
            && self.presence.iter().map(|byte| byte.count_ones() as usize).sum::<usize>() == rows
    }

    /// Whether `row` holds a value, rather than being missing or null.
    pub(crate) fn holds(&self, row: usize) -> bool {
        bit(&self.presence, row) && !bit(&self.nulls, row)
    }

    pub(crate) fn is_reference(&self) -> bool {
        matches!(self.values, ColumnValues::References(_))
    }

    pub(crate) fn cell(&self, row: usize) -> OQLResult<TypedCell<'_>> {
        if row >= self.values.len() {
            return Err(storage_error("typed segment row index is out of bounds"));
        }
        if !bit(&self.presence, row) {
            return Ok(TypedCell::Missing);
        }
        if bit(&self.nulls, row) {
            return Ok(TypedCell::Null);
        }
        match &self.values {
            ColumnValues::Strings { offsets, bytes } => {
                let start = offsets[row] as usize;
                let end = offsets[row + 1] as usize;
                Ok(TypedCell::String(
                    std::str::from_utf8(&bytes[start..end])
                        .map_err(|_| storage_error("typed string is not valid UTF-8"))?,
                ))
            }
            ColumnValues::Integers(values) => Ok(TypedCell::Integer(values[row])),
            ColumnValues::Floats(values) => Ok(TypedCell::Float(values[row])),
            ColumnValues::Booleans(values) => Ok(TypedCell::Boolean(values[row] != 0)),
            ColumnValues::DateTimes(values) => Ok(TypedCell::DateTime(values[row])),
            ColumnValues::References(values) => Ok(TypedCell::Reference(values[row])),
            ColumnValues::Vectors { dimension, values } => {
                Ok(TypedCell::Vector(&values[row * dimension..(row + 1) * dimension]))
            }
            ColumnValues::Blobs { offsets, bytes, .. } => Ok(TypedCell::Blob(
                &bytes[offsets[row] as usize..offsets[row + 1] as usize],
            )),
        }
    }
}

impl TypedColumn {
    /// How many rows the column covers.
    pub(crate) fn rows(&self) -> usize {
        self.values.len()
    }

    /// Whether a value of the column may hold a reference to another row.
    pub(crate) fn holds_references(&self) -> bool {
        self.is_reference() || matches!(self.values, ColumnValues::Blobs { references: true, .. })
    }

    /// Roughly what the column takes in memory.
    pub(crate) fn bytes(&self) -> usize {
        let rows = self.values.len();
        self.presence.len()
            + self.nulls.len()
            + match &self.values {
                ColumnValues::Strings { offsets, bytes } => offsets.len() * 4 + bytes.len(),
                ColumnValues::Booleans(_) => rows,
                ColumnValues::DateTimes(_) => rows * std::mem::size_of::<DateTime<Utc>>(),
                ColumnValues::References(_) => rows * std::mem::size_of::<ObjRef>(),
                ColumnValues::Integers(_) | ColumnValues::Floats(_) => rows * 8,
                ColumnValues::Vectors { values, .. } => values.len() * 4,
                ColumnValues::Blobs { offsets, bytes, .. } => offsets.len() * 4 + bytes.len(),
            }
    }

    /// One field of `rows` as a column, in their order. `None` when the
    /// field's type has no column form, or a row holds a value of another
    /// type than the field declares.
    pub(crate) fn of_rows(
        field_name: &str,
        field_type: &FieldType,
        rows: &[Arc<Document>],
        vectors: bool,
    ) -> OQLResult<Option<Self>> {
        let Some(mut builder) = ColumnBuilder::new(field_name, field_type, rows.len(), vectors) else {
            return Ok(None);
        };
        for document in rows {
            builder.push(document)?;
        }
        builder.finish()
    }
}

/// Makes a column of one field, a row at a time, so that the rows need not
/// all be in hand at once.
pub(crate) struct ColumnBuilder {
    name: String,
    presence: Vec<u8>,
    nulls: Vec<u8>,
    values: ColumnValues,
    rows: usize,
    /// A row held a value of another type than the field declares.
    mistyped: bool,
}

impl ColumnBuilder {
    /// `None` when the field's type has no column form. A vector has one
    /// only for a caller that asks with `vectors`: it is made in memory to
    /// be searched, and nothing else is given one.
    pub(crate) fn new(
        field_name: &str,
        field_type: &FieldType,
        expected_rows: usize,
        vectors: bool,
    ) -> Option<Self> {
        let values = match field_type.vector_dimension().filter(|_| vectors) {
            Some(dimension) => ColumnValues::Vectors {
                dimension: dimension as usize,
                values: Vec::with_capacity(expected_rows * dimension as usize),
            },
            None => empty_values(column_kind(field_type)?, expected_rows),
        };
        Some(Self {
            name: field_name.to_string(),
            presence: Vec::with_capacity(expected_rows.div_ceil(8)),
            nulls: Vec::with_capacity(expected_rows.div_ceil(8)),
            values,
            rows: 0,
            mistyped: false,
        })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn push(&mut self, document: &Document) -> OQLResult<()> {
        let index = self.rows;
        self.rows += 1;
        if index / 8 >= self.presence.len() {
            self.presence.push(0);
            self.nulls.push(0);
        }
        if self.mistyped {
            return Ok(());
        }
        let Some(value) = document.fields.get(&self.name) else {
            return push_default(&mut self.values);
        };
        set_bit(&mut self.presence, index);
        if value.is_null() {
            set_bit(&mut self.nulls, index);
            return push_default(&mut self.values);
        }
        if push_value(&mut self.values, value).is_err() {
            self.mistyped = true;
        }
        Ok(())
    }

    /// `None` when a row held a value of another type than the field
    /// declares.
    pub(crate) fn finish(mut self) -> OQLResult<Option<TypedColumn>> {
        if self.mistyped {
            return Ok(None);
        }
        finish_strings(&mut self.values)?;
        Ok(Some(TypedColumn {
            field_id: 0,
            presence: self.presence,
            nulls: self.nulls,
            values: self.values,
            integer_min: None,
            integer_max: None,
        }))
    }
}

impl TypedColumn {
    /// The rows `start..end` as a column of their own. `start` is a multiple
    /// of eight. The bounds on its integers stay those of the whole column.
    fn slice(&self, start: usize, end: usize) -> OQLResult<Self> {
        let bitmap = |bits: &[u8]| {
            let mut bits = bits[start / 8..end.div_ceil(8)].to_vec();
            if !(end - start).is_multiple_of(8) {
                if let Some(last) = bits.last_mut() {
                    *last &= (1 << ((end - start) % 8)) - 1;
                }
            }
            bits
        };
        let values = match &self.values {
            ColumnValues::Strings { offsets, bytes } => {
                let from = offsets[start];
                ColumnValues::Strings {
                    offsets: offsets[start..=end].iter().map(|offset| offset - from).collect(),
                    bytes: bytes[from as usize..offsets[end] as usize].to_vec(),
                }
            }
            ColumnValues::Integers(values) => ColumnValues::Integers(values[start..end].to_vec()),
            ColumnValues::Floats(values) => ColumnValues::Floats(values[start..end].to_vec()),
            ColumnValues::Booleans(values) => ColumnValues::Booleans(values[start..end].to_vec()),
            ColumnValues::DateTimes(values) => ColumnValues::DateTimes(values[start..end].to_vec()),
            ColumnValues::References(values) => {
                ColumnValues::References(values[start..end].to_vec())
            }
            ColumnValues::Vectors { .. } => {
                return Err(storage_error(
                    "a vector column is made in memory to be searched and is not written to a segment",
                ))
            }
            ColumnValues::Blobs {
                offsets,
                bytes,
                references,
            } => {
                let from = offsets[start];
                ColumnValues::Blobs {
                    offsets: offsets[start..=end].iter().map(|offset| offset - from).collect(),
                    bytes: bytes[from as usize..offsets[end] as usize].to_vec(),
                    references: *references,
                }
            }
        };
        Ok(Self {
            field_id: self.field_id,
            presence: bitmap(&self.presence),
            nulls: bitmap(&self.nulls),
            values,
            integer_min: self.integer_min,
            integer_max: self.integer_max,
        })
    }

    /// Make room for `rows` rows in all, short of the text of strings.
    fn reserve(&mut self, rows: usize) {
        let more = rows.saturating_sub(self.values.len());
        self.presence.reserve(more.div_ceil(8));
        self.nulls.reserve(more.div_ceil(8));
        match &mut self.values {
            ColumnValues::Strings { offsets, bytes }
            | ColumnValues::Blobs { offsets, bytes, .. } => {
                offsets.reserve(more);
                let held = self.presence.len() * 8;
                if held > 0 {
                    bytes.reserve(bytes.len() * more / held);
                }
            }
            ColumnValues::Integers(values) => values.reserve(more),
            ColumnValues::Floats(values) => values.reserve(more),
            ColumnValues::Booleans(values) => values.reserve(more),
            ColumnValues::DateTimes(values) => values.reserve(more),
            ColumnValues::References(values) => values.reserve(more),
            ColumnValues::Vectors { .. } => {}
        }
    }

    /// Put the rows of `next` after these, which are a multiple of eight.
    fn append(&mut self, next: Self) -> OQLResult<()> {
        let disagree = || storage_error("typed segment blocks disagree on their columns");
        if self.field_id != next.field_id || !self.values.len().is_multiple_of(8) {
            return Err(disagree());
        }
        self.presence.extend(next.presence);
        self.nulls.extend(next.nulls);
        match (&mut self.values, next.values) {
            (
                ColumnValues::Strings { offsets, bytes },
                ColumnValues::Strings {
                    offsets: next_offsets,
                    bytes: next_bytes,
                },
            ) => {
                let from = as_u32(bytes.len(), "typed string column")?;
                as_u32(bytes.len() + next_bytes.len(), "typed string column")?;
                offsets.extend(next_offsets.iter().skip(1).map(|offset| offset + from));
                bytes.extend(next_bytes);
            }
            (
                ColumnValues::Blobs {
                    offsets,
                    bytes,
                    references,
                },
                ColumnValues::Blobs {
                    offsets: next_offsets,
                    bytes: next_bytes,
                    references: next_references,
                },
            ) => {
                let from = as_u32(bytes.len(), "typed blob column")?;
                as_u32(bytes.len() + next_bytes.len(), "typed blob column")?;
                offsets.extend(next_offsets.iter().skip(1).map(|offset| offset + from));
                bytes.extend(next_bytes);
                *references |= next_references;
            }
            (ColumnValues::Integers(values), ColumnValues::Integers(next)) => values.extend(next),
            (ColumnValues::Floats(values), ColumnValues::Floats(next)) => values.extend(next),
            (ColumnValues::Booleans(values), ColumnValues::Booleans(next)) => values.extend(next),
            (ColumnValues::DateTimes(values), ColumnValues::DateTimes(next)) => values.extend(next),
            (ColumnValues::References(values), ColumnValues::References(next)) => {
                values.extend(next)
            }
            _ => return Err(disagree()),
        }
        Ok(())
    }
}

fn directory_len(descriptor: &TypedSegmentDescriptor) -> usize {
    descriptor.lookup_len.div_ceil(PAGE_BYTES) * 4
        + descriptor.row_count.div_ceil(BLOCK_ROWS) * 8
        + 4
}

/// The length and checksum of each block, from a segment's directory.
fn block_table(
    descriptor: &TypedSegmentDescriptor,
    directory: &[u8],
) -> OQLResult<Vec<(usize, u32)>> {
    let listed = directory.len() - 4;
    if directory.len() != directory_len(descriptor)
        || crc32fast::hash(&directory[..listed]) != get_u32(directory, listed)?
    {
        return Err(storage_error("typed segment block directory is invalid"));
    }
    let pages = descriptor.lookup_len.div_ceil(PAGE_BYTES) * 4;
    directory[pages..listed]
        .chunks_exact(8)
        .map(|entry| Ok((get_u32(entry, 0)? as usize, get_u32(entry, 4)?)))
        .collect()
}

/// Reads this many bytes at this place in a segment's body.
pub(crate) type BodyReader<'a> = dyn Fn(usize, usize) -> OQLResult<Vec<u8>> + 'a;

/// A segment written in blocks, read a piece at a time: one row costs a few
/// pages of ids and the block that holds it, however long the segment.
pub(crate) struct SegmentBlocks {
    descriptor: TypedSegmentDescriptor,
    /// Where each block starts in the body, its length and its checksum.
    blocks: Vec<(usize, usize, u32)>,
    page_checksums: Vec<u32>,
    /// Pages of the lookup prefix read so far.
    pages: Vec<std::sync::OnceLock<Box<[u8]>>>,
}

impl SegmentBlocks {
    /// Whether a segment with this header is written in blocks.
    pub(crate) fn written_in(descriptor: &TypedSegmentDescriptor) -> bool {
        descriptor.format_version >= VERSION_V5
    }

    pub(crate) fn count(descriptor: &TypedSegmentDescriptor) -> usize {
        descriptor.row_count.div_ceil(BLOCK_ROWS)
    }

    /// The block that holds `row`, and the row's place in it.
    pub(crate) fn place(row: usize) -> (usize, usize) {
        (row / BLOCK_ROWS, row % BLOCK_ROWS)
    }

    pub(crate) fn open(
        descriptor: TypedSegmentDescriptor,
        read: &BodyReader<'_>,
    ) -> OQLResult<Self> {
        let directory = read(descriptor.lookup_len, directory_len(&descriptor))?;
        let table = block_table(&descriptor, &directory)?;
        let mut at = descriptor.lookup_len + directory.len();
        let blocks = table
            .into_iter()
            .map(|(length, checksum)| {
                let start = at;
                at += length;
                (start, length, checksum)
            })
            .collect();
        if at != descriptor.encoded_len - HEADER_LEN {
            return Err(storage_error("typed segment block directory is invalid"));
        }
        let page_count = descriptor.lookup_len.div_ceil(PAGE_BYTES);
        let page_checksums = directory[..page_count * 4]
            .chunks_exact(4)
            .map(|checksum| get_u32(checksum, 0))
            .collect::<OQLResult<_>>()?;
        Ok(Self {
            descriptor,
            blocks,
            page_checksums,
            pages: (0..page_count).map(|_| Default::default()).collect(),
        })
    }

    /// The bytes `start..end` of the lookup prefix.
    fn lookup(&self, start: usize, end: usize, read: &BodyReader<'_>) -> OQLResult<Vec<u8>> {
        if start > end || end > self.descriptor.lookup_len {
            return Err(storage_error("typed identity ID offset is invalid"));
        }
        let mut bytes = Vec::with_capacity(end - start);
        let mut at = start;
        while at < end {
            let number = at / PAGE_BYTES;
            let first = number * PAGE_BYTES;
            let page = match self.pages[number].get() {
                Some(page) => page,
                None => {
                    let page = read(first, PAGE_BYTES.min(self.descriptor.lookup_len - first))?;
                    if crc32fast::hash(&page) != self.page_checksums[number] {
                        return Err(storage_error("typed segment lookup checksum mismatch"));
                    }
                    self.pages[number].get_or_init(|| page.into_boxed_slice())
                }
            };
            let until = (end - first).min(page.len());
            bytes.extend_from_slice(&page[at - first..until]);
            at = first + until;
        }
        Ok(bytes)
    }

    /// The bytes of the lookup prefix held in memory.
    pub(crate) fn held_bytes(&self) -> usize {
        self.pages
            .iter()
            .filter_map(|page| page.get())
            .map(|page| page.len())
            .sum()
    }

    pub(crate) fn object_ref(&self, row: usize, read: &BodyReader<'_>) -> OQLResult<ObjRef> {
        if row >= self.descriptor.row_count {
            return Err(storage_error("typed identity row is out of bounds"));
        }
        Ok(ObjRef::new(get_u64(&self.lookup(row * 8, row * 8 + 8, read)?, 0)?))
    }

    pub(crate) fn object_refs(
        &self,
        rows: std::ops::Range<usize>,
        read: &BodyReader<'_>,
        into: &mut Vec<ObjRef>,
    ) -> OQLResult<()> {
        if rows.start > rows.end || rows.end > self.descriptor.row_count {
            return Err(storage_error("typed identity row is out of bounds"));
        }
        let bytes = self.lookup(rows.start * 8, rows.end * 8, read)?;
        for at in 0..rows.len() {
            into.push(ObjRef::new(get_u64(&bytes, at * 8)?));
        }
        Ok(())
    }

    pub(crate) fn document_id(&self, row: usize, read: &BodyReader<'_>) -> OQLResult<String> {
        if row >= self.descriptor.row_count {
            return Err(storage_error("typed identity row is out of bounds"));
        }
        let offsets = self.descriptor.row_count * 8;
        let ids = offsets + (self.descriptor.row_count + 1) * 4;
        let bounds = self.lookup(offsets + row * 4, offsets + row * 4 + 8, read)?;
        let start = get_u32(&bounds, 0)? as usize;
        let end = get_u32(&bounds, 4)? as usize;
        String::from_utf8(self.lookup(ids + start, ids + end, read)?)
            .map_err(|_| storage_error("typed identity document ID is not UTF-8"))
    }

    pub(crate) fn find_document_id(
        &self,
        id: &str,
        read: &BodyReader<'_>,
    ) -> OQLResult<Option<usize>> {
        let mut low = 0;
        let mut high = self.descriptor.row_count;
        while low < high {
            let middle = low + (high - low) / 2;
            match self.document_id(middle, read)?.as_str().cmp(id) {
                std::cmp::Ordering::Less => low = middle + 1,
                std::cmp::Ordering::Greater => high = middle,
                std::cmp::Ordering::Equal => return Ok(Some(middle)),
            }
        }
        Ok(None)
    }

    /// One block's rows, as a segment of its own, and its size on disk.
    pub(crate) fn block(
        &self,
        number: usize,
        read: &BodyReader<'_>,
    ) -> OQLResult<(TypedSegment, usize)> {
        let &(start, length, checksum) = self
            .blocks
            .get(number)
            .ok_or_else(|| storage_error("typed segment row index is out of bounds"))?;
        let bytes = read(start, length)?;
        if crc32fast::hash(&bytes) != checksum {
            return Err(storage_error("typed segment block checksum mismatch"));
        }
        let first = number * BLOCK_ROWS;
        let rows = BLOCK_ROWS.min(self.descriptor.row_count - first);
        let mut segment = TypedSegment {
            authoritative: self.descriptor.authoritative,
            collection_id: self.descriptor.collection_id,
            schema_version: self.descriptor.schema_version,
            object_refs: Vec::with_capacity(rows),
            document_ids: Vec::with_capacity(rows),
            document_versions: Vec::with_capacity(rows),
            created_at: Vec::with_capacity(rows),
            updated_at: Vec::with_capacity(rows),
            columns: Vec::new(),
        };
        for row in first..first + rows {
            segment.object_refs.push(self.object_ref(row, read)?);
            segment.document_ids.push(self.document_id(row, read)?);
        }
        segment.append_block(&bytes, rows, self.descriptor.column_count)?;
        segment.validate()?;
        Ok((segment, length))
    }
}

impl ColumnValues {
    fn kind(&self) -> u8 {
        match self {
            Self::Strings { .. } => KIND_STRING,
            Self::Integers(_) => KIND_INTEGER,
            Self::Floats(_) => KIND_FLOAT,
            Self::Booleans(_) => KIND_BOOLEAN,
            Self::DateTimes(_) => KIND_DATETIME,
            Self::References(_) => KIND_REFERENCE,
            Self::Vectors { .. } => KIND_VECTOR,
            Self::Blobs { .. } => KIND_BLOB,
        }
    }

    fn validate(&self, rows: usize) -> OQLResult<()> {
        let valid = match self {
            Self::Strings { offsets, bytes } => {
                validate_offsets(offsets, bytes.len(), rows).is_ok()
                    && offsets.windows(2).all(|range| {
                        std::str::from_utf8(&bytes[range[0] as usize..range[1] as usize]).is_ok()
                    })
            }
            Self::Blobs { offsets, bytes, .. } => {
                validate_offsets(offsets, bytes.len(), rows).is_ok()
            }
            Self::Integers(values) => values.len() == rows,
            Self::Floats(values) => values.len() == rows,
            Self::Booleans(values) => {
                values.len() == rows && values.iter().all(|value| *value <= 1)
            }
            Self::DateTimes(values) => values.len() == rows,
            Self::References(values) => values.len() == rows,
            Self::Vectors { dimension, values } => *dimension > 0 && values.len() == rows * dimension,
        };
        if valid {
            Ok(())
        } else {
            Err(storage_error("typed segment column values are invalid"))
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Strings { offsets, .. } | Self::Blobs { offsets, .. } => {
                offsets.len().saturating_sub(1)
            }
            Self::Integers(values) => values.len(),
            Self::Floats(values) => values.len(),
            Self::Booleans(values) => values.len(),
            Self::DateTimes(values) => values.len(),
            Self::References(values) => values.len(),
            Self::Vectors { dimension, values } => values.len() / (*dimension).max(1),
        }
    }
}

/// A row for [`TypedSegment::build_from`].
pub(crate) enum SegmentRow<'a> {
    /// The row as a document, under its reference.
    Document(ObjRef, &'a Document),
    /// The row at this place of a segment that holds it.
    Stored(&'a TypedSegment, usize),
}

fn build_column(
    field_id: u16,
    field_name: &str,
    kind: u8,
    rows: &[SegmentRow<'_>],
) -> OQLResult<TypedColumn> {
    let bitmap_len = rows.len().div_ceil(8);
    let mut presence = vec![0; bitmap_len];
    let mut nulls = vec![0; bitmap_len];
    let mut values = empty_values(kind, rows.len());
    let mut integer_min = None;
    let mut integer_max = None;
    let mut widen = |value: i64| {
        integer_min = Some(integer_min.map_or(value, |current: i64| current.min(value)));
        integer_max = Some(integer_max.map_or(value, |current: i64| current.max(value)));
    };
    for (index, row) in rows.iter().enumerate() {
        let document = match row {
            SegmentRow::Document(_, document) => document,
            SegmentRow::Stored(stored, at) => {
                // The cell goes from one column to the other as it is.
                let column = stored
                    .any_column(field_id)
                    .ok_or_else(|| storage_error("authoritative typed segment is missing a field"))?;
                match column.cell(*at)? {
                    TypedCell::Missing => push_default(&mut values)?,
                    TypedCell::Null => {
                        set_bit(&mut presence, index);
                        set_bit(&mut nulls, index);
                        push_default(&mut values)?;
                    }
                    cell => {
                        set_bit(&mut presence, index);
                        push_cell(&mut values, cell)?;
                        // A cell is copied without decoding it, so the
                        // new column may hold what the old one did.
                        if let (
                            ColumnValues::Blobs { references, .. },
                            ColumnValues::Blobs { references: held, .. },
                        ) = (&mut values, &column.values)
                        {
                            *references |= *held;
                        }
                        if let TypedCell::Integer(value) = cell {
                            widen(value);
                        }
                    }
                }
                continue;
            }
        };
        let Some(value) = document.fields.get(field_name) else {
            push_default(&mut values)?;
            continue;
        };
        set_bit(&mut presence, index);
        if value.is_null() {
            set_bit(&mut nulls, index);
            push_default(&mut values)?;
            continue;
        }
        push_value(&mut values, value)?;
        if let Value::Integer(value) = value {
            widen(*value);
        }
    }
    finish_strings(&mut values)?;
    Ok(TypedColumn {
        field_id,
        presence,
        nulls,
        values,
        integer_min,
        integer_max,
    })
}

fn empty_values(kind: u8, rows: usize) -> ColumnValues {
    match kind {
        KIND_STRING => ColumnValues::Strings {
            offsets: Vec::with_capacity(rows + 1),
            bytes: Vec::new(),
        },
        KIND_INTEGER => ColumnValues::Integers(Vec::with_capacity(rows)),
        KIND_FLOAT => ColumnValues::Floats(Vec::with_capacity(rows)),
        KIND_BOOLEAN => ColumnValues::Booleans(Vec::with_capacity(rows)),
        KIND_DATETIME => ColumnValues::DateTimes(Vec::with_capacity(rows)),
        KIND_REFERENCE => ColumnValues::References(Vec::with_capacity(rows)),
        KIND_BLOB => ColumnValues::Blobs {
            offsets: Vec::with_capacity(rows + 1),
            bytes: Vec::new(),
            references: false,
        },
        _ => unreachable!("column kind was validated"),
    }
}

fn push_default(values: &mut ColumnValues) -> OQLResult<()> {
    match values {
        ColumnValues::Strings { offsets, bytes } => {
            offsets.push(as_u32(bytes.len(), "typed string column")?)
        }
        ColumnValues::Blobs { offsets, bytes, .. } => {
            offsets.push(as_u32(bytes.len(), "typed blob column")?)
        }
        ColumnValues::Integers(values) => values.push(0),
        ColumnValues::Floats(values) => values.push(0.0),
        ColumnValues::Booleans(values) => values.push(0),
        ColumnValues::DateTimes(values) => values.push(timestamp(0, 0)?),
        ColumnValues::References(values) => values.push(ObjRef::null()),
        ColumnValues::Vectors { dimension, values } => values.resize(values.len() + *dimension, 0.0),
    }
    Ok(())
}

fn push_value(values: &mut ColumnValues, value: &Value) -> OQLResult<()> {
    match (values, value) {
        (ColumnValues::Strings { offsets, bytes }, Value::String(value)) => {
            offsets.push(as_u32(bytes.len(), "typed string column")?);
            bytes.extend_from_slice(value.as_bytes());
        }
        (
            ColumnValues::Blobs {
                offsets,
                bytes,
                references,
            },
            value,
        ) => {
            offsets.push(as_u32(bytes.len(), "typed blob column")?);
            encode_dynamic(value, bytes, 0)?;
            *references |= holds_reference(value);
        }
        (ColumnValues::Integers(values), Value::Integer(value)) => values.push(*value),
        (ColumnValues::Floats(values), Value::Float(value)) => values.push(*value),
        (ColumnValues::Booleans(values), Value::Boolean(value)) => values.push(u8::from(*value)),
        (ColumnValues::DateTimes(values), Value::DateTime(value)) => values.push(*value),
        (ColumnValues::References(values), Value::Reference(value)) => values.push(*value),
        // A vector, or one stored as a list before vectors were packed.
        (ColumnValues::Vectors { dimension, values }, value) => match value.as_vector() {
            Some(numbers) if numbers.len() == *dimension => values.extend_from_slice(&numbers),
            _ => return Err(storage_error("a vector of another length than its field declares")),
        },
        _ => {
            return Err(storage_error(
                "typed segment value disagrees with its schema field type",
            ))
        }
    }
    Ok(())
}

fn push_cell(values: &mut ColumnValues, cell: TypedCell<'_>) -> OQLResult<()> {
    match (values, cell) {
        (ColumnValues::Strings { offsets, bytes }, TypedCell::String(value)) => {
            offsets.push(as_u32(bytes.len(), "typed string column")?);
            bytes.extend_from_slice(value.as_bytes());
        }
        (ColumnValues::Blobs { offsets, bytes, .. }, TypedCell::Blob(value)) => {
            offsets.push(as_u32(bytes.len(), "typed blob column")?);
            bytes.extend_from_slice(value);
        }
        (ColumnValues::Integers(values), TypedCell::Integer(value)) => values.push(value),
        (ColumnValues::Floats(values), TypedCell::Float(value)) => values.push(value),
        (ColumnValues::Booleans(values), TypedCell::Boolean(value)) => values.push(u8::from(value)),
        (ColumnValues::DateTimes(values), TypedCell::DateTime(value)) => values.push(value),
        (ColumnValues::References(values), TypedCell::Reference(value)) => values.push(value),
        _ => {
            return Err(storage_error(
                "typed segment value disagrees with its schema field type",
            ))
        }
    }
    Ok(())
}

fn finish_strings(values: &mut ColumnValues) -> OQLResult<()> {
    if let ColumnValues::Strings { offsets, bytes } | ColumnValues::Blobs { offsets, bytes, .. } =
        values
    {
        offsets.push(as_u32(bytes.len(), "typed string column")?);
    }
    Ok(())
}

/// Whether a reference is anywhere in `value`.
fn holds_reference(value: &Value) -> bool {
    match value {
        Value::Reference(_) | Value::GlobalReference(_) => true,
        Value::List(values) => values.iter().any(holds_reference),
        Value::Object(fields) => fields.values().any(holds_reference),
        _ => false,
    }
}

fn column_kind(field_type: &FieldType) -> Option<u8> {
    match field_type {
        FieldType::Optional(inner) => column_kind(inner),
        FieldType::String => Some(KIND_STRING),
        FieldType::Integer => Some(KIND_INTEGER),
        FieldType::Float => Some(KIND_FLOAT),
        FieldType::Boolean => Some(KIND_BOOLEAN),
        FieldType::DateTime => Some(KIND_DATETIME),
        FieldType::Reference(_) => Some(KIND_REFERENCE),
        FieldType::Object | FieldType::Vector { .. } | FieldType::List(_) | FieldType::Point => None,
    }
}

fn encode_column(column: &TypedColumn, rows: usize, body: &mut Vec<u8>) -> OQLResult<()> {
    let (value_bytes, auxiliary) = encode_values(&column.values)?;
    let (value_bytes, values_compressed) = compress_if_useful(value_bytes);
    let (auxiliary, auxiliary_compressed) = compress_if_useful(auxiliary);
    let mut header = [0u8; COLUMN_HEADER_LEN];
    put_u16(&mut header, 0, column.field_id);
    header[2] = column.values.kind();
    header[3] = if column.integer_min.is_some() {
        FLAG_INTEGER_STATS
    } else {
        0
    } | if values_compressed {
        FLAG_VALUES_LZ4
    } else {
        0
    } | if auxiliary_compressed {
        FLAG_AUXILIARY_LZ4
    } else {
        0
    } | if matches!(column.values, ColumnValues::Blobs { references: true, .. }) {
        FLAG_HOLDS_REFERENCES
    } else {
        0
    };
    put_u32(
        &mut header,
        4,
        as_u32(column.presence.len(), "typed presence bitmap")?,
    );
    put_u32(
        &mut header,
        8,
        as_u32(column.nulls.len(), "typed null bitmap")?,
    );
    put_u64(&mut header, 12, value_bytes.len() as u64);
    put_u64(&mut header, 20, auxiliary.len() as u64);
    put_i64(&mut header, 28, column.integer_min.unwrap_or_default());
    put_i64(&mut header, 36, column.integer_max.unwrap_or_default());
    put_u32(
        &mut header,
        44,
        checksum_parts(&[&column.presence, &column.nulls, &value_bytes, &auxiliary]),
    );
    debug_assert_eq!(column.presence.len(), rows.div_ceil(8));
    body.extend_from_slice(&header);
    body.extend_from_slice(&column.presence);
    body.extend_from_slice(&column.nulls);
    body.extend_from_slice(&value_bytes);
    body.extend_from_slice(&auxiliary);
    Ok(())
}

fn decode_column(
    body: &[u8],
    cursor: &mut usize,
    rows: usize,
    check: bool,
) -> OQLResult<TypedColumn> {
    let header = take(body, cursor, COLUMN_HEADER_LEN)?;
    let field_id = get_u16(header, 0)?;
    let kind = header[2];
    let flags = header[3];
    let has_integer_stats = flags & FLAG_INTEGER_STATS != 0;
    let mut known = FLAG_INTEGER_STATS | FLAG_VALUES_LZ4 | FLAG_AUXILIARY_LZ4;
    if kind == KIND_BLOB {
        known |= FLAG_HOLDS_REFERENCES;
    }
    if flags & !known != 0 {
        return Err(storage_error("typed segment column flags are invalid"));
    }
    let presence_len = get_u32(header, 4)? as usize;
    let null_len = get_u32(header, 8)? as usize;
    let value_len = usize::try_from(get_u64(header, 12)?)
        .map_err(|_| storage_error("typed column value length overflows this platform"))?;
    let auxiliary_len = usize::try_from(get_u64(header, 20)?)
        .map_err(|_| storage_error("typed column auxiliary length overflows this platform"))?;
    if presence_len != rows.div_ceil(8) || null_len != rows.div_ceil(8) {
        return Err(storage_error("typed segment bitmap length is invalid"));
    }
    let presence = take(body, cursor, presence_len)?.to_vec();
    let nulls = take(body, cursor, null_len)?.to_vec();
    let encoded_values = take(body, cursor, value_len)?;
    let encoded_auxiliary = take(body, cursor, auxiliary_len)?;
    if check
        && checksum_parts(&[&presence, &nulls, encoded_values, encoded_auxiliary])
            != get_u32(header, 44)?
    {
        return Err(storage_error("typed segment column checksum is invalid"));
    }
    let expected_values = encoded_value_len(kind, rows)?;
    let value_bytes = decompress_if_flagged(
        encoded_values,
        flags & FLAG_VALUES_LZ4 != 0,
        expected_values,
    )?;
    let auxiliary = decompress_if_flagged(
        encoded_auxiliary,
        flags & FLAG_AUXILIARY_LZ4 != 0,
        MAX_TYPED_COLUMN_BYTES,
    )?;
    if value_bytes.len() != expected_values {
        return Err(storage_error(
            "typed column decompressed value length is invalid",
        ));
    }
    let mut values = decode_values(kind, &value_bytes, &auxiliary, rows)?;
    if let ColumnValues::Blobs { references, .. } = &mut values {
        *references = flags & FLAG_HOLDS_REFERENCES != 0;
    }
    Ok(TypedColumn {
        field_id,
        presence,
        nulls,
        values,
        integer_min: has_integer_stats.then(|| get_i64(header, 28)).transpose()?,
        integer_max: has_integer_stats.then(|| get_i64(header, 36)).transpose()?,
    })
}

fn compress_if_useful(bytes: Vec<u8>) -> (Vec<u8>, bool) {
    if bytes.len() < COMPRESSION_MIN_BYTES {
        return (bytes, false);
    }
    let compressed = lz4_flex::compress_prepend_size(&bytes);
    if compressed.len().saturating_add(8) < bytes.len() {
        (compressed, true)
    } else {
        (bytes, false)
    }
}

fn decompress_if_flagged(bytes: &[u8], compressed: bool, maximum: usize) -> OQLResult<Vec<u8>> {
    if !compressed {
        return Ok(bytes.to_vec());
    }
    let declared = bytes
        .get(..4)
        .map(|prefix| u32::from_le_bytes(prefix.try_into().expect("four-byte prefix")) as usize)
        .ok_or_else(|| storage_error("typed column compression frame is truncated"))?;
    if declared > maximum {
        return Err(storage_error(
            "typed column decompressed length exceeds its bound",
        ));
    }
    lz4_flex::decompress_size_prepended(bytes)
        .map_err(|_| storage_error("typed column compression frame is invalid"))
}

fn encoded_value_len(kind: u8, rows: usize) -> OQLResult<usize> {
    let width = match kind {
        KIND_STRING | KIND_BLOB => 4,
        KIND_INTEGER | KIND_FLOAT | KIND_REFERENCE => 8,
        KIND_BOOLEAN => 1,
        KIND_DATETIME => 12,
        _ => return Err(storage_error("typed column kind is unknown")),
    };
    let elements = if matches!(kind, KIND_STRING | KIND_BLOB) {
        rows.checked_add(1)
    } else {
        Some(rows)
    }
    .ok_or_else(|| storage_error("typed column row count overflow"))?;
    elements
        .checked_mul(width)
        .ok_or_else(|| storage_error("typed column value length overflow"))
}

fn encode_values(values: &ColumnValues) -> OQLResult<(Vec<u8>, Vec<u8>)> {
    let mut bytes = Vec::new();
    let auxiliary = match values {
        ColumnValues::Vectors { .. } => {
            return Err(storage_error(
                "a vector column is made in memory to be searched and is not written to a segment",
            ))
        }
        ColumnValues::Strings {
            offsets,
            bytes: strings,
        } => {
            for offset in offsets {
                bytes.extend_from_slice(&offset.to_le_bytes());
            }
            strings.clone()
        }
        ColumnValues::Blobs {
            offsets,
            bytes: blobs,
            ..
        } => {
            for offset in offsets {
                bytes.extend_from_slice(&offset.to_le_bytes());
            }
            blobs.clone()
        }
        ColumnValues::Integers(values) => {
            for value in values {
                bytes.extend_from_slice(&value.to_le_bytes());
            }
            Vec::new()
        }
        ColumnValues::DateTimes(values) => {
            for value in values {
                encode_timestamp(*value, &mut bytes);
            }
            Vec::new()
        }
        ColumnValues::Floats(values) => {
            for value in values {
                bytes.extend_from_slice(&value.to_bits().to_le_bytes());
            }
            Vec::new()
        }
        ColumnValues::Booleans(values) => {
            bytes.extend_from_slice(values);
            Vec::new()
        }
        ColumnValues::References(values) => {
            for value in values {
                bytes.extend_from_slice(&value.packed().to_le_bytes());
            }
            Vec::new()
        }
    };
    Ok((bytes, auxiliary))
}

fn decode_values(
    kind: u8,
    values: &[u8],
    auxiliary: &[u8],
    rows: usize,
) -> OQLResult<ColumnValues> {
    let mut cursor = 0;
    let decoded = match kind {
        KIND_STRING => {
            let offsets = read_u32_array(values, &mut cursor, rows + 1)?;
            validate_offsets(&offsets, auxiliary.len(), rows)?;
            ColumnValues::Strings {
                offsets,
                bytes: auxiliary.to_vec(),
            }
        }
        KIND_BLOB => {
            let offsets = read_u32_array(values, &mut cursor, rows + 1)?;
            validate_offsets(&offsets, auxiliary.len(), rows)?;
            ColumnValues::Blobs {
                offsets,
                bytes: auxiliary.to_vec(),
                references: false,
            }
        }
        KIND_INTEGER => ColumnValues::Integers(read_i64_array(values, &mut cursor, rows)?),
        KIND_FLOAT => ColumnValues::Floats(
            read_u64_array(values, &mut cursor, rows)?
                .into_iter()
                .map(f64::from_bits)
                .collect(),
        ),
        KIND_BOOLEAN => {
            let booleans = take(values, &mut cursor, rows)?.to_vec();
            ColumnValues::Booleans(booleans)
        }
        KIND_DATETIME => ColumnValues::DateTimes(read_datetime_array(values, &mut cursor, rows)?),
        KIND_REFERENCE => ColumnValues::References(
            read_u64_array(values, &mut cursor, rows)?
                .into_iter()
                .map(ObjRef::new)
                .collect(),
        ),
        _ => return Err(storage_error("unknown typed segment column kind")),
    };
    if cursor != values.len() || (!matches!(kind, KIND_STRING | KIND_BLOB) && !auxiliary.is_empty()) {
        return Err(storage_error("typed segment column length is invalid"));
    }
    Ok(decoded)
}

fn validate_offsets(offsets: &[u32], bytes_len: usize, rows: usize) -> OQLResult<()> {
    if offsets.len() != rows + 1
        || offsets.first() != Some(&0)
        || offsets.last().map(|offset| *offset as usize) != Some(bytes_len)
        || offsets.windows(2).any(|pair| pair[0] > pair[1])
    {
        return Err(storage_error("typed string offsets are invalid"));
    }
    Ok(())
}

fn decode_strings(offsets: &[u32], bytes: &[u8], rows: usize) -> OQLResult<Vec<String>> {
    validate_offsets(offsets, bytes.len(), rows)?;
    offsets
        .windows(2)
        .map(|range| {
            std::str::from_utf8(&bytes[range[0] as usize..range[1] as usize])
                .map(str::to_owned)
                .map_err(|_| storage_error("typed segment string is not valid UTF-8"))
        })
        .collect()
}

fn bit(bitmap: &[u8], index: usize) -> bool {
    bitmap[index / 8] & (1 << (index % 8)) != 0
}

fn set_bit(bitmap: &mut [u8], index: usize) {
    bitmap[index / 8] |= 1 << (index % 8);
}

fn timestamp(seconds: i64, nanoseconds: u32) -> OQLResult<DateTime<Utc>> {
    Utc.timestamp_opt(seconds, nanoseconds)
        .single()
        .ok_or_else(|| storage_error("typed segment timestamp is out of range"))
}

fn encode_timestamp(timestamp: DateTime<Utc>, output: &mut Vec<u8>) {
    output.extend_from_slice(&timestamp.timestamp().to_le_bytes());
    output.extend_from_slice(&timestamp.timestamp_subsec_nanos().to_le_bytes());
}

fn read_datetime_array(
    bytes: &[u8],
    cursor: &mut usize,
    count: usize,
) -> OQLResult<Vec<DateTime<Utc>>> {
    let raw = take(
        bytes,
        cursor,
        count
            .checked_mul(12)
            .ok_or_else(|| storage_error("typed segment datetime array overflow"))?,
    )?;
    raw.chunks_exact(12)
        .map(|chunk| {
            let seconds = i64::from_le_bytes(chunk[..8].try_into().expect("eight-byte seconds"));
            let nanoseconds =
                u32::from_le_bytes(chunk[8..].try_into().expect("four-byte nanoseconds"));
            timestamp(seconds, nanoseconds)
        })
        .collect()
}

fn take<'a>(bytes: &'a [u8], cursor: &mut usize, length: usize) -> OQLResult<&'a [u8]> {
    let end = cursor
        .checked_add(length)
        .ok_or_else(|| storage_error("typed segment offset overflow"))?;
    let value = bytes
        .get(*cursor..end)
        .ok_or_else(|| storage_error("typed segment is truncated"))?;
    *cursor = end;
    Ok(value)
}

fn read_u64_array(bytes: &[u8], cursor: &mut usize, count: usize) -> OQLResult<Vec<u64>> {
    let raw = take(
        bytes,
        cursor,
        count
            .checked_mul(8)
            .ok_or_else(|| storage_error("typed segment array overflow"))?,
    )?;
    Ok(raw
        .chunks_exact(8)
        .map(|chunk| u64::from_le_bytes(chunk.try_into().expect("eight-byte chunk")))
        .collect())
}

fn read_i64_array(bytes: &[u8], cursor: &mut usize, count: usize) -> OQLResult<Vec<i64>> {
    Ok(read_u64_array(bytes, cursor, count)?
        .into_iter()
        .map(|value| value as i64)
        .collect())
}

fn read_u32_array(bytes: &[u8], cursor: &mut usize, count: usize) -> OQLResult<Vec<u32>> {
    let raw = take(
        bytes,
        cursor,
        count
            .checked_mul(4)
            .ok_or_else(|| storage_error("typed segment array overflow"))?,
    )?;
    Ok(raw
        .chunks_exact(4)
        .map(|chunk| u32::from_le_bytes(chunk.try_into().expect("four-byte chunk")))
        .collect())
}

fn as_u16(value: usize, context: &str) -> OQLResult<u16> {
    u16::try_from(value).map_err(|_| storage_error(&format!("{context} exceeds its format limit")))
}

fn as_u32(value: usize, context: &str) -> OQLResult<u32> {
    u32::try_from(value).map_err(|_| storage_error(&format!("{context} exceeds its format limit")))
}

fn get_u16(bytes: &[u8], offset: usize) -> OQLResult<u16> {
    let raw = bytes
        .get(offset..offset + 2)
        .ok_or_else(|| storage_error("typed segment integer is truncated"))?;
    Ok(u16::from_le_bytes(raw.try_into().expect("two-byte slice")))
}

fn get_u32(bytes: &[u8], offset: usize) -> OQLResult<u32> {
    let raw = bytes
        .get(offset..offset + 4)
        .ok_or_else(|| storage_error("typed segment integer is truncated"))?;
    Ok(u32::from_le_bytes(raw.try_into().expect("four-byte slice")))
}

fn get_u64(bytes: &[u8], offset: usize) -> OQLResult<u64> {
    let raw = bytes
        .get(offset..offset + 8)
        .ok_or_else(|| storage_error("typed segment integer is truncated"))?;
    Ok(u64::from_le_bytes(
        raw.try_into().expect("eight-byte slice"),
    ))
}

fn get_i64(bytes: &[u8], offset: usize) -> OQLResult<i64> {
    Ok(get_u64(bytes, offset)? as i64)
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) {
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) {
    bytes[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn put_i64(bytes: &mut [u8], offset: usize, value: i64) {
    bytes[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn checksum_parts(parts: &[&[u8]]) -> u32 {
    let mut checksum = crc32fast::Hasher::new();
    for part in parts {
        checksum.update(part);
    }
    checksum.finalize()
}

fn storage_error(message: &str) -> OQLError {
    OQLError::storage_error(message, None)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::ReferenceType;
    use std::collections::HashMap;

    fn fixture() -> (CompiledSchema, Schema, Vec<(ObjRef, Arc<Document>)>) {
        let schema = Schema::new(
            "events".into(),
            HashMap::from([
                ("active".into(), FieldType::Boolean),
                ("message".into(), FieldType::String),
                (
                    "optional".into(),
                    FieldType::Optional(Box::new(FieldType::String)),
                ),
                ("sequence".into(), FieldType::Integer),
                (
                    "parent".into(),
                    FieldType::Optional(Box::new(FieldType::Reference(ReferenceType::new(
                        "events".into(),
                    )))),
                ),
            ]),
        );
        let compiled = CompiledSchema::first(&schema, 7).unwrap();
        let now = Utc::now();
        let mut first = Document::with_id(
            "a".into(),
            "events".into(),
            crate::document::Fields::from_iter([
                ("active".into(), Value::Boolean(true)),
                ("message".into(), Value::String("alpha".into())),
                ("sequence".into(), Value::Integer(-3)),
                ("optional".into(), Value::Null),
                ("parent".into(), Value::Null),
            ]),
        );
        first.created_at = now;
        first.updated_at = now;
        first.version = 4;
        let mut second = Document::with_id(
            "b".into(),
            "events".into(),
            crate::document::Fields::from_iter([
                ("active".into(), Value::Boolean(false)),
                ("message".into(), Value::String("βeta".into())),
                ("sequence".into(), Value::Integer(9)),
                (
                    "parent".into(),
                    Value::Reference(ObjRef::from_parts(7, 1, 1)),
                ),
            ]),
        );
        second.created_at = now;
        second.updated_at = now;
        (
            compiled,
            schema,
            vec![
                (ObjRef::from_parts(7, 1, 1), Arc::new(first)),
                (ObjRef::from_parts(7, 2, 1), Arc::new(second)),
            ],
        )
    }

    /// A segment made of rows taken from another segment's columns is
    /// the segment made of the same rows as documents, in any mixture and
    /// any order, down to its encoded bytes.
    #[test]
    fn a_segment_built_from_stored_rows_is_the_one_built_from_their_documents() {
        let (compiled, schema, rows) = fixture();
        let stored = TypedSegment::decode(
            &TypedSegment::build(&compiled, &schema, &rows).unwrap().encode().unwrap(),
        )
        .unwrap();
        // A third row, which no segment holds yet.
        let mut third = Document::with_id(
            "c".into(),
            "events".into(),
            crate::document::Fields::from_iter([
                ("active".into(), Value::Boolean(true)),
                ("message".into(), Value::String("gamma".into())),
                ("sequence".into(), Value::Integer(40)),
                ("optional".into(), Value::String("set".into())),
            ]),
        );
        third.created_at = rows[0].1.created_at;
        third.updated_at = rows[0].1.updated_at;
        let third = (ObjRef::from_parts(7, 3, 1), Arc::new(third));

        // The stored rows the other way round, with the new row between.
        let as_documents = vec![rows[1].clone(), third.clone(), rows[0].clone()];
        let from_documents = TypedSegment::build(&compiled, &schema, &as_documents).unwrap();
        let mixed = [
            SegmentRow::Stored(&stored, 1),
            SegmentRow::Document(third.0, third.1.as_ref()),
            SegmentRow::Stored(&stored, 0),
        ];
        let from_stored = TypedSegment::build_from(&compiled, &schema, &mixed).unwrap();
        assert_eq!(from_stored, from_documents);
        assert!(from_stored.authoritative);
        assert_eq!(from_stored.encode().unwrap(), from_documents.encode().unwrap());
        for (at, (_, document)) in as_documents.iter().enumerate() {
            assert_eq!(from_stored.decode_document(at, &compiled).unwrap(), **document);
        }

        // A row of a segment made under another version of the schema is
        // not taken as it is.
        let mut other = stored.clone();
        other.schema_version += 1;
        assert!(TypedSegment::build_from(&compiled, &schema, &[SegmentRow::Stored(&other, 0)]).is_err());
    }

    #[test]
    fn scalar_segment_round_trips_missing_null_utf8_stats_and_metadata() {
        let (compiled, schema, rows) = fixture();
        let segment = TypedSegment::build(&compiled, &schema, &rows).unwrap();
        let encoded = segment.encode().unwrap();
        let decoded = TypedSegment::decode(&encoded).unwrap();
        assert_eq!(decoded, segment);
        assert!(decoded.authoritative);
        assert_eq!(decoded.decode_document(0, &compiled).unwrap(), *rows[0].1);
        assert_eq!(decoded.decode_document(1, &compiled).unwrap(), *rows[1].1);
        assert_eq!(decoded.document_ids, ["a", "b"]);
        let optional_id = compiled
            .fields
            .iter()
            .find(|field| field.name == "optional")
            .unwrap()
            .id;
        let optional = decoded.column(optional_id).unwrap();
        assert!(bit(&optional.presence, 0));
        assert!(bit(&optional.nulls, 0));
        assert!(!bit(&optional.presence, 1));
        assert!(!bit(&optional.nulls, 1));
        assert_eq!(optional.cell(0).unwrap(), TypedCell::Null);
        assert_eq!(optional.cell(1).unwrap(), TypedCell::Missing);
        let sequence_id = compiled
            .fields
            .iter()
            .find(|field| field.name == "sequence")
            .unwrap()
            .id;
        let sequence = decoded.column(sequence_id).unwrap();
        assert_eq!(sequence.integer_min, Some(-3));
        assert_eq!(sequence.integer_max, Some(9));
        assert_eq!(sequence.cell(0).unwrap(), TypedCell::Integer(-3));
        assert_eq!(sequence.cell(1).unwrap(), TypedCell::Integer(9));
    }

    #[test]
    fn descriptor_discovers_row_group_without_decoding_payload() {
        let (compiled, schema, rows) = fixture();
        let encoded = TypedSegment::build(&compiled, &schema, &rows)
            .unwrap()
            .encode()
            .unwrap();
        let descriptor = TypedSegment::descriptor(&encoded[..HEADER_LEN]).unwrap();
        assert!(descriptor.authoritative);
        assert_eq!(descriptor.collection_id, compiled.collection_id);
        assert_eq!(descriptor.schema_version, compiled.version);
        assert_eq!(descriptor.row_count, rows.len());
        assert_eq!(descriptor.column_count, compiled.fields.len());
        assert_eq!(descriptor.encoded_len, encoded.len());
        assert!(descriptor.lookup_len < descriptor.identity_len);
        assert!(descriptor.identity_len < encoded.len() - HEADER_LEN);
        assert!(descriptor.lookup_checksum.is_some());

        let identity = TypedSegment::decode_identity(
            descriptor,
            Arc::from(&encoded[HEADER_LEN..HEADER_LEN + descriptor.lookup_len]),
        )
        .unwrap();
        assert_eq!(identity.object_ref(0).unwrap(), rows[0].0);
        assert_eq!(identity.object_ref(1).unwrap(), rows[1].0);
        assert_eq!(identity.document_id(0).unwrap(), "a");
        assert_eq!(identity.document_id(1).unwrap(), "b");

        let mut corrupt_identity = encoded[HEADER_LEN..HEADER_LEN + descriptor.lookup_len].to_vec();
        *corrupt_identity.last_mut().unwrap() ^= 0x01;
        assert!(TypedSegment::decode_identity(descriptor, Arc::from(corrupt_identity)).is_err());

        let mut corrupt_metadata = encoded.clone();
        corrupt_metadata[HEADER_LEN + descriptor.lookup_len] ^= 0x5a;
        TypedSegment::decode_identity(
            descriptor,
            Arc::from(&corrupt_metadata[HEADER_LEN..HEADER_LEN + descriptor.lookup_len]),
        )
        .unwrap();
        assert!(TypedSegment::decode(&corrupt_metadata).is_err());

        let mut corrupt_payload = encoded;
        *corrupt_payload.last_mut().unwrap() ^= 0x5a;
        assert_eq!(
            TypedSegment::descriptor(&corrupt_payload[..HEADER_LEN]).unwrap(),
            descriptor
        );
        assert!(TypedSegment::decode(&corrupt_payload).is_err());
    }

    #[test]
    fn segment_rejects_header_body_and_column_corruption() {
        let (compiled, schema, rows) = fixture();
        let encoded = TypedSegment::build(&compiled, &schema, &rows)
            .unwrap()
            .encode()
            .unwrap();
        for offset in [0, HEADER_LEN, encoded.len() - 1] {
            let mut corrupted = encoded.clone();
            corrupted[offset] ^= 0x5a;
            assert!(TypedSegment::decode(&corrupted).is_err(), "offset={offset}");
        }
        assert!(TypedSegment::decode(&encoded[..encoded.len() - 1]).is_err());
    }

    #[test]
    fn segment_rejects_too_many_rows() {
        let (compiled, schema, fixture_rows) = fixture();
        let row = fixture_rows[0].clone();
        let rows = vec![row; MAX_ROWS + 1];
        assert!(TypedSegment::build(&compiled, &schema, &rows).is_err());
    }

    #[test]
    fn repetitive_columns_are_compressed_and_remain_authoritative() {
        let schema = Schema::new(
            "logs".into(),
            HashMap::from([
                ("message".into(), FieldType::String),
                ("level".into(), FieldType::Integer),
            ]),
        );
        let compiled = CompiledSchema::first(&schema, 9).unwrap();
        let rows = (0..2_048)
            .map(|index| {
                (
                    ObjRef::from_parts(9, index + 1, 1),
                    Arc::new(Document::with_id(
                        format!("log-{index:04}"),
                        "logs".into(),
                        crate::document::Fields::from_iter([
                            (
                                "message".into(),
                                Value::String("repeated stack frame".repeat(8).into()),
                            ),
                            ("level".into(), Value::Integer(50)),
                        ]),
                    )),
                )
            })
            .collect::<Vec<_>>();
        let uncompressed_strings = rows
            .iter()
            .map(|(_, document)| match &document.fields["message"] {
                Value::String(value) => value.len(),
                _ => 0,
            })
            .sum::<usize>();
        let encoded = TypedSegment::build(&compiled, &schema, &rows)
            .unwrap()
            .encode()
            .unwrap();
        assert!(
            encoded.len() < uncompressed_strings / 2,
            "encoded={} raw_strings={uncompressed_strings}",
            encoded.len()
        );
        let decoded = TypedSegment::decode(&encoded).unwrap();
        assert!(decoded.authoritative);
        assert_eq!(
            decoded.decode_document(1_337, &compiled).unwrap(),
            *rows[1_337].1
        );
    }

    /// A segment as version 4 wrote it: one run of each column, no blocks.
    fn encode_v4(segment: &TypedSegment) -> Vec<u8> {
        let blocked = segment.encode().unwrap();
        let rows = segment.row_count();
        let lookup_len = TypedSegment::descriptor(&blocked).unwrap().lookup_len;
        let mut body = blocked[HEADER_LEN..HEADER_LEN + lookup_len].to_vec();
        for version in &segment.document_versions {
            body.extend_from_slice(&version.to_le_bytes());
        }
        for timestamp in segment.created_at.iter().chain(&segment.updated_at) {
            encode_timestamp(*timestamp, &mut body);
        }
        for column in &segment.columns {
            encode_column(column, rows, &mut body).unwrap();
        }
        let mut encoded = blocked[..HEADER_LEN].to_vec();
        put_u16(&mut encoded, 4, VERSION_V4);
        put_u64(&mut encoded, 24, body.len() as u64);
        put_u32(&mut encoded, 32, crc32fast::hash(&body));
        encoded.extend(body);
        encoded
    }

    /// Rows of the fixture's schema, with values missing and null at
    /// intervals that do not line up with blocks or bytes.
    fn many_rows(count: u64) -> (CompiledSchema, Schema, Vec<(ObjRef, Arc<Document>)>) {
        let (compiled, schema, fixture_rows) = fixture();
        let rows = (0..count)
            .map(|index| {
                let mut document = (*fixture_rows[0].1).clone();
                document.id = format!("row-{index:06}");
                document.version = index + 1;
                document
                    .fields
                    .insert("sequence".into(), Value::Integer(index as i64 - 100));
                document.fields.insert(
                    "message".into(),
                    Value::String(format!("message {}", "x".repeat(index as usize % 7)).into()),
                );
                if index % 3 == 0 {
                    document.fields.remove("optional");
                } else if index % 5 == 0 {
                    document
                        .fields
                        .insert("optional".into(), Value::String("set".into()));
                }
                (ObjRef::from_parts(7, index as u32 + 1, 1), Arc::new(document))
            })
            .collect();
        (compiled, schema, rows)
    }

    fn open_blocks(encoded: &[u8]) -> OQLResult<SegmentBlocks> {
        let read = |at: usize, length: usize| Ok(encoded[HEADER_LEN + at..][..length].to_vec());
        SegmentBlocks::open(TypedSegment::descriptor(encoded)?, &read)
    }

    #[test]
    fn a_row_read_from_its_block_is_the_row_the_whole_segment_holds() {
        for count in [1, 255, 256, 257, 1_000, 2_048] {
            let (compiled, schema, rows) = many_rows(count);
            let segment = TypedSegment::build(&compiled, &schema, &rows).unwrap();
            let encoded = segment.encode().unwrap();
            assert_eq!(TypedSegment::decode(&encoded).unwrap(), segment, "{count} rows");
            let blocks = open_blocks(&encoded).unwrap();
            let read = |at: usize, length: usize| Ok(encoded[HEADER_LEN + at..][..length].to_vec());
            for (row, (object_ref, document)) in rows.iter().enumerate() {
                assert_eq!(blocks.object_ref(row, &read).unwrap(), *object_ref);
                assert_eq!(blocks.document_id(row, &read).unwrap(), document.id);
                assert_eq!(blocks.find_document_id(&document.id, &read).unwrap(), Some(row));
            }
            assert_eq!(blocks.find_document_id("absent", &read).unwrap(), None);
            for number in 0..count.div_ceil(BLOCK_ROWS as u64) as usize {
                let (block, _) = blocks.block(number, &read).unwrap();
                for within in 0..block.row_count() {
                    let row = number * BLOCK_ROWS + within;
                    assert_eq!(
                        block.decode_document(within, &compiled).unwrap(),
                        *rows[row].1,
                        "{count} rows, row {row}"
                    );
                }
            }
            assert!(blocks.object_ref(rows.len(), &read).is_err());
        }
    }

    #[test]
    fn a_segment_written_before_blocks_is_still_read() {
        let (compiled, schema, rows) = many_rows(700);
        let segment = TypedSegment::build(&compiled, &schema, &rows).unwrap();
        let encoded = encode_v4(&segment);
        let descriptor = TypedSegment::descriptor(&encoded).unwrap();
        assert!(!SegmentBlocks::written_in(&descriptor));
        assert!(TypedSegment::written_as_now(&descriptor));
        assert_eq!(TypedSegment::decode(&encoded).unwrap(), segment);
        let lookup = &encoded[HEADER_LEN..HEADER_LEN + descriptor.lookup_len];
        let identity = TypedSegment::decode_identity(descriptor, Arc::from(lookup)).unwrap();
        assert_eq!(identity.find_document_id("row-000650").unwrap(), Some(650));
    }

    #[test]
    fn a_damaged_piece_of_a_blocked_segment_is_refused() {
        let (compiled, schema, rows) = many_rows(600);
        let encoded = TypedSegment::build(&compiled, &schema, &rows)
            .unwrap()
            .encode()
            .unwrap();
        let descriptor = TypedSegment::descriptor(&encoded).unwrap();
        let prefix = HEADER_LEN + descriptor.lookup_len;
        // The ids, the directory and the last block.
        for offset in [prefix - 1, prefix + 1, encoded.len() - 1] {
            let mut damaged = encoded.clone();
            damaged[offset] ^= 0x5a;
            assert!(TypedSegment::decode(&damaged).is_err(), "offset={offset}");
            let read = |at: usize, length: usize| Ok(damaged[HEADER_LEN + at..][..length].to_vec());
            let piecemeal = open_blocks(&damaged).and_then(|blocks| {
                blocks.document_id(599, &read)?;
                blocks.block(2, &read).map(|_| ())
            });
            assert!(piecemeal.is_err(), "offset={offset}");
        }
        let mut newer = encoded.clone();
        put_u16(&mut newer, 4, VERSION_V6 + 1);
        assert!(TypedSegment::descriptor(&newer).is_err());
    }

    /// Rows with a field of every kind that only a blob column holds. Every
    /// third row refers to another through its object and its list.
    fn nested_rows(count: u64) -> (CompiledSchema, Schema, Vec<(ObjRef, Arc<Document>)>) {
        let schema = Schema::new(
            "events".into(),
            HashMap::from([
                ("name".into(), FieldType::String),
                ("meta".into(), FieldType::Object),
                (
                    "tags".into(),
                    FieldType::Optional(Box::new(FieldType::List(Box::new(FieldType::String)))),
                ),
                ("embedding".into(), FieldType::Vector { dim: 3 }),
                ("at".into(), FieldType::Point),
            ]),
        );
        let compiled = CompiledSchema::first(&schema, 7).unwrap();
        let rows = (0..count)
            .map(|index| {
                let other = Value::Reference(ObjRef::from_parts(3, index as u32 + 1, 1));
                let mut meta = crate::document::Fields::default();
                meta.insert("n".into(), Value::Integer(index as i64));
                meta.insert(
                    "owner".into(),
                    if index % 3 == 0 { other.clone() } else { Value::Null },
                );
                let mut fields = crate::document::Fields::default();
                fields.insert("name".into(), Value::String(format!("row {index}").into()));
                fields.insert("meta".into(), Value::Object(meta));
                match index % 4 {
                    0 => {}
                    1 => drop(fields.insert("tags".into(), Value::Null)),
                    _ => drop(fields.insert(
                        "tags".into(),
                        Value::List(vec![Value::String("a".into()), other]),
                    )),
                }
                fields.insert("embedding".into(), Value::Vector(vec![index as f32, 0.5, -1.0]));
                fields.insert(
                    "at".into(),
                    Value::List(vec![Value::Float(3.4), Value::Float(6.5)]),
                );
                let mut document = Document::new("events".into(), fields);
                document.id = format!("row-{index:06}");
                (ObjRef::from_parts(7, index as u32 + 1, 1), Arc::new(document))
            })
            .collect();
        (compiled, schema, rows)
    }

    fn references_held(segment: &TypedSegment, compiled: &CompiledSchema, field: &str) -> bool {
        let id = compiled.fields.iter().find(|known| known.name == field).unwrap().id;
        match segment.any_column(id).unwrap().values {
            ColumnValues::Blobs { references, .. } => references,
            _ => panic!("{field} is not a blob column"),
        }
    }

    #[test]
    fn a_blob_column_gives_back_the_rows_it_was_built_from() {
        for count in [1, 256, 257, 1_000] {
            let (compiled, schema, rows) = nested_rows(count);
            let segment = TypedSegment::build(&compiled, &schema, &rows).unwrap();
            assert!(segment.authoritative);
            assert!(segment.matches_schema(&compiled, &schema));
            let encoded = segment.encode().unwrap();
            let descriptor = TypedSegment::descriptor(&encoded).unwrap();
            assert_eq!(descriptor.format_version, VERSION_V6);
            assert!(TypedSegment::written_as_now(&descriptor));
            assert!(SegmentBlocks::written_in(&descriptor));
            let decoded = TypedSegment::decode(&encoded).unwrap();
            assert_eq!(decoded, segment, "{count} rows");
            assert!(references_held(&decoded, &compiled, "meta"));
            assert!(!references_held(&decoded, &compiled, "embedding"));
            assert!(!references_held(&decoded, &compiled, "at"));
            let blocks = open_blocks(&encoded).unwrap();
            let read = |at: usize, length: usize| Ok(encoded[HEADER_LEN + at..][..length].to_vec());
            for (row, (_, document)) in rows.iter().enumerate() {
                assert_eq!(decoded.decode_document(row, &compiled).unwrap(), **document);
                let (number, within) = SegmentBlocks::place(row);
                let (block, _) = blocks.block(number, &read).unwrap();
                assert_eq!(block.decode_document(within, &compiled).unwrap(), **document);
            }

            // Rows copied from a segment hold what the rows they came from do.
            let stored = (0..rows.len())
                .map(|row| SegmentRow::Stored(&decoded, row))
                .collect::<Vec<_>>();
            let copied = TypedSegment::build_from(&compiled, &schema, &stored).unwrap();
            assert_eq!(copied, segment, "{count} rows copied");
        }
    }

    #[test]
    fn a_blob_column_says_whether_it_holds_a_reference() {
        let (compiled, schema, rows) = nested_rows(2);
        // The first row refers to another from its object; its list is absent.
        let first = TypedSegment::build(&compiled, &schema, &rows[..1]).unwrap();
        assert!(references_held(&first, &compiled, "meta"));
        assert!(!references_held(&first, &compiled, "tags"));
        // The second refers to nothing.
        let second = TypedSegment::build(&compiled, &schema, &rows[1..]).unwrap();
        assert!(!references_held(&second, &compiled, "meta"));
    }

    #[test]
    fn a_blob_column_is_not_read_by_queries_and_refuses_damage() {
        let (compiled, schema, rows) = nested_rows(600);
        let segment = TypedSegment::build(&compiled, &schema, &rows).unwrap();
        for field in &compiled.fields {
            assert_eq!(segment.column(field.id).is_some(), field.name == "name", "{}", field.name);
            assert!(segment.any_column(field.id).is_some(), "{}", field.name);
        }
        let encoded = segment.encode().unwrap();
        let mut damaged = encoded.clone();
        *damaged.last_mut().unwrap() ^= 0x5a;
        assert!(TypedSegment::decode(&damaged).is_err());
        let read = |at: usize, length: usize| Ok(damaged[HEADER_LEN + at..][..length].to_vec());
        assert!(open_blocks(&damaged).unwrap().block(2, &read).is_err());
    }

    #[test]
    fn rows_with_large_values_are_built_into_more_segments() {
        let (compiled, schema, rows) = nested_rows(600);
        let given = rows
            .iter()
            .map(|(object_ref, document)| SegmentRow::Document(*object_ref, document.as_ref()))
            .collect::<Vec<_>>();
        let whole = TypedSegment::build_within(&compiled, &schema, &given, usize::MAX).unwrap();
        assert_eq!(whole.len(), 1);
        let split = TypedSegment::build_within(&compiled, &schema, &given, 4_096).unwrap();
        assert!(split.len() > 1);
        let mut at = 0;
        for segment in &split {
            for row in 0..segment.row_count() {
                assert_eq!(segment.decode_document(row, &compiled).unwrap(), *rows[at].1);
                at += 1;
            }
        }
        assert_eq!(at, rows.len());
        // One row is never split, whatever the limit.
        assert_eq!(TypedSegment::build_within(&compiled, &schema, &given[..1], 0).unwrap().len(), 1);
    }

    #[test]
    #[ignore]
    fn time_whole_decodes() {
        let (compiled, schema, rows) = many_rows(65_536);
        let segment = TypedSegment::build(&compiled, &schema, &rows).unwrap();
        for (name, encoded) in [("v4", encode_v4(&segment)), ("v5", segment.encode().unwrap())] {
            let mut times = (0..15)
                .map(|_| {
                    let started = std::time::Instant::now();
                    std::hint::black_box(TypedSegment::decode(&encoded).unwrap());
                    started.elapsed().as_secs_f64() * 1000.0
                })
                .collect::<Vec<_>>();
            times.sort_by(f64::total_cmp);
            println!("{name}: {} bytes, {:.2} ms", encoded.len(), times[7]);
        }
    }
}
