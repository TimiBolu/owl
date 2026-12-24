# Column segments for rows with nested fields

Status: all five steps done; results under "Results". Measured on `0c69d3a`,
2026-12-23.

## Problem

A collection goes into column segments only when every field has a column
form. `column_kind` (`src/storage_engine/column_segment.rs`) gives none to
`Object`, `List`, `Vector` or `Point`. One such field leaves the segment not
`authoritative`, and `flush_compaction_typed_chunk` then writes every row of
the chunk as a record.

In the storefront at 100,000 orders, `orders`, `customers` and `products`
(112,000 rows) are records for this reason.

## Decision

Give each of these fields a **blob column**: one byte string per row, holding
the value in the encoding records already use (`encode_dynamic`), compressed
with LZ4 in blocks. Do not split nested values into a column per leaf.

## Measurements

The 112,000 rows that are records today, from a throwaway build:

| Layout | Size |
|---|---:|
| Records and their directory (today) | 43.6 MB |
| Scalar columns + blob columns, field names kept | 13.6 MB |
| Scalar columns + blob columns, field names dropped | 13.0 MB |
| Scalar columns + one column per nested leaf | 12.6 MB |

The last three include 9.3 MB of scalar columns and ids, and 0.5 MB of
offsets. The blob sizes were compressed as one block per chunk. The leaf
layout leaves out the extra presence bits it would need.

Keeping field names costs 0.6 MB after compression. Dropping them would need
a second value encoding tied to the schema, and `Object` fields declare no
shape to drop them by. Splitting leaves saves 1 MB and needs nested presence,
list offsets and mixed-type leaves. Neither is worth it for size.

Expected effect on the merged checkpoint (73.6 MB today): about 41 MB. That
is 43.6 MB replaced by 13.6 MB, plus about 3 MB less in the `ids` index, which
lists record rows, and about 0.4 MB more in the typed locator. This is
arithmetic on measured parts, not a measured file.

It will not by itself bring the whole directory to that size. See "Not
covered".

## Format

- New column kind `KIND_BLOB`, used only on disk. `column_kind` must keep
  returning `None` for these types: `ColumnBuilder` uses it to build the
  in-memory columns that queries read, which must not change. Segment building
  gets its own function.
- Layout: blocks of 256 rows, as every column has (see "Reading one row"). A
  blob block holds its row offsets and values. LZ4 looks back at most 64 KiB,
  so blocks near that size should lose little compression.
- Segments with blob columns are written as version 6, since version 5 is the
  blocked layout without them. `written_as_now` keeps accepting versions 4 and
  5, so existing segments are not rewritten until their rows change.
- A vector is stored as its numbers, a point as its list, both through the
  same encoding.

## Reading one row

Reading a row must cost one block per column, never a segment.

Today `TypedSegmentHandle::load` reads, checks and decodes a whole segment of
up to 65,536 rows to return one row of it. Timed on 200,000 rows of five
scalar fields, reading one row by id just after opening, median of 7: 22.6 ms
from column segments, 0.30 ms from records. Once the segment is loaded both
take about 0.02 ms. `payments` and `reviews` pay the first figure today.

So version 5 writes rows in self-contained blocks of 256, each holding the
versions, times and every column of those rows:

- The ids and object references stay where version 4 had them, at the front,
  uncompressed. They gain a checksum per 4 KB page, so that one row's id is
  read without the others. Once a segment has been asked for 32 ids this way,
  they are all read at once.
- After them a directory gives each block's length and checksum.
- A row read reads and decodes one block. A scan decodes every block into
  whole columns, as before, and keeps them.
- Decoded blocks are cached and count towards the segment memory limit. Once
  more than half of a segment's blocks have been asked for, the whole segment
  is decoded.

Blocking by rows rather than by column needs no second decoder: a block is
decoded by the code that decodes a column. A read that wants one column still
decodes the others of its 256 rows.

Measured on the Linux machine at 200,000 rows of five scalar fields:

| | `9de64f6` | Blocks of 256 |
|---|---:|---:|
| First read by id after opening | 7.8 to 9.5 ms | 0.10 to 0.12 ms |
| Read of another row once warm | 0.009 ms | 0.003 ms |
| First filtered count, fastest of 61 | 22 ms | 26 ms |
| Disk | 14.9 MB | 16.3 MB |

The count is slower because decoding a segment in blocks costs more than
decoding it in one piece. Blocks of 1,024 rows took 15.8 MB, with a 0.25 ms
first read and no faster count.

## Deletes

A delete never reads a segment. It asks the reverse-reference index, which is
filled from the whole row when the row is written, nested references included.
The index is at risk only where it is worked out again from segments, and both
places read reference *columns* only:

- `add_carried_segment_indexes`, when compaction builds indexes from scratch.
- `derive_reverse_references`, which rebuilds the index at open when it has no
  pages, and checks it in the audit.

A nested reference dropped there lets a delete succeed that should be refused.

The rule: both take their keys from `document_reverse_keys` on a decoded row,
the function writes use. Each blob column records whether any of its values
holds a reference, set by the encoder from the values themselves, and only
those columns need decoding. The schema cannot say this: an `Object` declares
nothing, and `referenced_schema` returns nothing for a list of objects.

The test: after every phase of `index_variation_test` (writes, checkpoint,
compaction, reopen), the reverse index equals the one worked out from all the
rows (`audit_reverse_references`). Its `mentors` and `stints` fields hold
references in a list and in the objects of a list.

## What writing blob columns changed

Compaction and the full checkpoint both write them. The full checkpoint has
to: it leaves out the record of a row already in a column segment, and then
builds every segment again.

- A query reads no blob column: `TypedSegment::column` does not give one, so
  a filter or a projection that needs the field takes the decoded row. A path
  into a field, such as `.meta.n`, is read from the row too, not taken as a
  missing value.
- A segment is built with at most 64 MiB of blob values; rows with more go
  into more segments. A segment of fewer than 2,048 rows is rebuilt at each
  compaction, so rows averaging over 32 KB of blob values are never carried
  over as they are.
- A checkpoint releases the decoded copies of rows that move into column
  segments, but keeps those of rows with a blob column, as it did when they
  were records.
- A reference flag is kept when rows are copied from segment to segment, so it
  can say a column holds a reference after the last row with one is gone. That
  costs a decode, nothing else.

## Places that change

1. `column_segment.rs`: blocks, the blob kind, validation, `matches_schema`,
   `decode_document_reading`.
2. `checkpoint.rs`: a segment handle that reads blocks instead of loading.
3. The two places under "Deletes".
4. Every reader that branches on `authoritative()`. These paths have never run
   for nested collections: id fences, row lookup, updates and deletes over a
   segment, recovery.
5. Memory accounting: count decoded blocks, not whole segments.

## Existing databases

They open unchanged: record rows stay readable. Rows become columns when a
full compaction chunks them again.

To check before building: a compaction working over existing index pages may
not visit unchanged records. If so, an old database converts only the rows
written since, and needs a one-time full rewrite to convert the rest.

An older build cannot read a version 5 segment. It must refuse with an error,
not misread; add a test.

## Steps

1. Blocked columns and ids, read a block at a time, for the scalar segments
   that exist today, with round-trip, corruption and old-version tests.
   Measure the first read and disk size against `0c69d3a`. This helps without
   the rest, and stops here if the first read is not close to a record's.
2. The blob column and the reverse-index test.
3. Write blob columns at compaction, with the two places under "Deletes".
4. Run the workspace tests, `index_variation_test` over 1,000 seeds (its
   `meta` object field then lives in segments), gauntlet and storefront.
5. Measure load time, size, first single-row read and resident memory.

## Results

`2b616cc` against `e8cc913`, the build before anything wrote blob columns, on
the Linux machine, 2026-12-24. Gauntlet `scale --people 10000` is 371,012
rows; storefront at 100,000 orders is 247,048.

| | Before | After |
|---|---:|---:|
| Storefront on disk | 99.9 MiB | 59.3 MiB |
| Gauntlet on disk, compacted | 152 MB | 85 MB |
| Storefront load | 7.5, 8.4 s | 8.0, 7.9 s |
| Gauntlet load | 13.7, 17.0 s | 16.0, 15.7 s |
| Gauntlet first checkpoint after load | 0.14, 0.20 s | 1.27, 1.27 s |
| Gauntlet compaction | 1.8, 1.9 s | 0.8, 0.9 s |
| First read of a person by id after opening | 0.136, 0.139 ms | 0.108, 0.108 ms |
| First read of a task by id after opening | 0.139, 0.142 ms | 0.160, 0.163 ms |
| Later read of a person by id | 3.7, 3.9 us | 2.7, 2.8 us |
| Storefront memory after reopening and querying | 430, 460 MiB | 376, 401 MiB |
| Gauntlet memory held just after loading | 277, 277 MB | 451, 393 MB |
| Gauntlet most held during loading | 608, 604 MB | 537, 537 MB |

Query times:

- Warm, no storefront or compacted gauntlet query got much worse; the total of
  the 44 gauntlet medians went from 451 to 443 ms.
- Reopened, the gauntlet total went from 826 to 515 ms. Queries that read a
  whole nested collection gained most: `h01` from 91 to 7 ms.
- Reopened, the first run of a query that reads a few scattered rows is slower:
  storefront `q01` went from 0.11 to 0.54 ms and `q02` from 0.40 to 2.0 ms,
  over three runs. Later runs are unchanged. Each row read decodes a block of
  256 rows with their blobs.

The slower checkpoint is probably a full rewrite, which starts once the data
written since the base passes half the base's size; the base is now much
smaller, and the disk size right after it (87 MB against 183 MB) fits. This
was not confirmed from a trace.

The first read by id comes from a timing added to `gauntlet scale`, the median
of nine opens with the file cache warm. The reopened query times used a
temporary switch that closes and opens the database after loading.

## Not covered

After `compact_and_reclaim` the storefront directory was still 104.3 MB,
against 105.5 MB before. At the last load checkpoint 18 MB of older part files
was no longer referenced, and about 14 MB sat in the newest generation outside
the merged image. Both should shrink with smaller rows, but why compaction
keeps them is a separate question, not investigated here.
