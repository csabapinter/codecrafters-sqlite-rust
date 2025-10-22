use anyhow::{bail, ensure, Context, Result};
use std::cmp::Ordering;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use crate::records::{
    compare_value_literal, decode_index_key, decode_table_row, is_text_serial, parse_varint,
    serial_type_length, Literal, Value,
};
use crate::schema::{
    parse_index_columns, read_root_page, IndexEntry, RequestedColumn, SchemaEntry,
};

// these are the constants from SQLite file format documentation
pub const HEADER_LEN: usize = 100;
const PAGE_SIZE_OFF: (usize, usize) = (16, 17);
const BTREE_HEADER_LEN: usize = 8;
pub const BTREE_HEADER_CELL_COUNT_OFF: (usize, usize) = (3, 4);
const CELL_POINTER_ENTRY_LEN: usize = 2;
const SCHEMA_BTREE_HEADER_OFF: usize = HEADER_LEN;
const SCHEMA_CELL_POINTER_ARRAY_OFF: usize = SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_LEN;
const TABLE_LEAF_PAGE_FLAG: u8 = 0x0D;
const TABLE_INTERIOR_PAGE_FLAG: u8 = 0x05;

// wrapper around the database file with cached header state and helper methods
pub struct Database {
    file: File,
    page_size: usize,
    schema_page: Vec<u8>,
    path: PathBuf,
}

impl Database {
    // construct a Database by opening the file, reading the header, and caching page 1
    pub fn open(path: &Path) -> Result<Self> {
        let mut file = open_db(path)?;
        let header = read_db_header(&mut file)?;
        let page_size = usize::from(read_u16_be(&header, PAGE_SIZE_OFF, "page size")?);
        ensure!(page_size >= HEADER_LEN, "Invalid page size: {}", page_size);

        let mut schema_page = vec![0u8; page_size];
        schema_page[..HEADER_LEN].copy_from_slice(&header);
        file.read_exact(&mut schema_page[HEADER_LEN..])
            .context("read first page body")?;

        Ok(Self {
            file,
            page_size,
            schema_page,
            path: path.to_path_buf(),
        })
    }

    pub fn page_size(&self) -> usize {
        self.page_size
    }

    // slice out the b-tree header that sits after the file header on page 1
    pub fn schema_header(&self) -> &[u8] {
        &self.schema_page[SCHEMA_BTREE_HEADER_OFF..SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_LEN]
    }

    // page 1 has an extra 100-byte file header, others begin at 0
    fn btree_header_offset(&self, page_number: u32) -> usize {
        if page_number == 1 {
            SCHEMA_BTREE_HEADER_OFF
        } else {
            0
        }
    }

    // walk the schema page and collect table metadata for downstream queries
    pub fn schema_entries(&self) -> Result<Vec<SchemaEntry>> {
        ensure!(
            self.schema_page.get(SCHEMA_BTREE_HEADER_OFF).copied() == Some(TABLE_LEAF_PAGE_FLAG),
            "Schema root page is not a table leaf"
        );

        let cell_count_offsets = (
            SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_CELL_COUNT_OFF.0,
            SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_CELL_COUNT_OFF.1,
        );
        let cell_count = usize::from(read_u16_be(
            &self.schema_page,
            cell_count_offsets,
            "schema leaf cell count",
        )?);

        // accumulate all rows that describe tables (including internal sqlite_ tables)
        let mut entries = Vec::new();
        for i in 0..cell_count {
            // each cell pointer is a 2-byte big-endian offset into the page body
            let pointer_index = SCHEMA_CELL_POINTER_ARRAY_OFF + i * CELL_POINTER_ENTRY_LEN;
            let cell_offset_bytes = self
                .schema_page
                .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
                .with_context(|| format!("cell pointer {} out of range", i))?;
            let cell_offset = usize::from(u16::from_be_bytes(
                cell_offset_bytes
                    .try_into()
                    .context("Cell pointer length mismatch")?,
            ));

            // read payload size and skip rowid to reach the record body
            let payload_size_info = parse_varint(&self.schema_page, cell_offset)?;
            let payload_size =
                usize::try_from(payload_size_info.value).context("Payload size exceeds usize")?;

            let rowid_info = parse_varint(&self.schema_page, payload_size_info.next)?;
            let payload_start = rowid_info.next;
            let payload_end = payload_start
                .checked_add(payload_size)
                .context("Cell payload range overflow")?;
            let payload = self
                .schema_page
                .get(payload_start..payload_end)
                .with_context(|| format!("Cell payload {} exceeds page bounds", i))?;

            // record headers begin with their own length in bytes
            let header_size_info = parse_varint(payload, 0)?;
            let header_size = usize::try_from(header_size_info.value)
                .context("Record header size exceeds usize")?;
            ensure!(
                header_size <= payload.len(),
                "Record header larger than payload"
            );

            // traverse the header varints to capture fields we care about
            let mut header_cursor = header_size_info.next;
            let mut value_offset = header_size;
            let mut record_type: Option<String> = None;
            let mut table_name: Option<String> = None;
            let mut root_page: Option<u32> = None;
            let mut sql: Option<String> = None;
            let mut column_index = 0usize;

            while header_cursor < header_size {
                // each serial type describes both the value kind and its byte length
                let serial_info = parse_varint(payload, header_cursor)?;
                header_cursor = serial_info.next;

                let length = serial_type_length(serial_info.value)?;
                let value_end = value_offset
                    .checked_add(length)
                    .context("Column value range overflow")?;
                let value_bytes = payload
                    .get(value_offset..value_end)
                    .with_context(|| format!("column {} exceeds payload bounds", column_index))?;

                match column_index {
                    0 if is_text_serial(serial_info.value) => {
                        record_type = Some(read_text(value_bytes)?);
                    }
                    2 if is_text_serial(serial_info.value) => {
                        table_name = Some(read_text(value_bytes)?);
                    }
                    3 => {
                        root_page = Some(read_root_page(serial_info.value, length, value_bytes)?);
                    }
                    4 if is_text_serial(serial_info.value) => {
                        sql = Some(read_text(value_bytes)?);
                    }
                    _ => {}
                }

                value_offset = value_end;
                column_index += 1;
            }

            if matches!(record_type.as_deref(), Some("table")) {
                if let (Some(name), Some(root)) = (table_name, root_page) {
                    entries.push(SchemaEntry {
                        tbl_name: name,
                        root_page: root,
                        sql,
                    });
                }
            }
        }

        entries.sort_by(|a, b| a.tbl_name.cmp(&b.tbl_name));
        Ok(entries)
    }

    // read sqlite_schema and gather metadata for every non-internal index
    fn schema_indexes(&self) -> Result<Vec<IndexEntry>> {
        ensure!(
            self.schema_page.get(SCHEMA_BTREE_HEADER_OFF).copied() == Some(TABLE_LEAF_PAGE_FLAG),
            "Schema root page is not a table leaf"
        );

        let cell_count_offsets = (
            SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_CELL_COUNT_OFF.0,
            SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_CELL_COUNT_OFF.1,
        );
        let cell_count = usize::from(read_u16_be(
            &self.schema_page,
            cell_count_offsets,
            "schema leaf cell count",
        )?);

        let mut entries = Vec::new();
        for i in 0..cell_count {
            let pointer_index = SCHEMA_CELL_POINTER_ARRAY_OFF + i * CELL_POINTER_ENTRY_LEN;
            let cell_offset_bytes = self
                .schema_page
                .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
                .with_context(|| format!("cell pointer {} out of range", i))?;
            let cell_offset = usize::from(u16::from_be_bytes(
                cell_offset_bytes
                    .try_into()
                    .context("Cell pointer length mismatch")?,
            ));

            let payload_size_info = parse_varint(&self.schema_page, cell_offset)?;
            let payload_size =
                usize::try_from(payload_size_info.value).context("Payload size exceeds usize")?;

            let rowid_info = parse_varint(&self.schema_page, payload_size_info.next)?;
            let payload_start = rowid_info.next;
            let payload_end = payload_start
                .checked_add(payload_size)
                .context("Cell payload range overflow")?;
            let payload = self
                .schema_page
                .get(payload_start..payload_end)
                .with_context(|| format!("Cell payload {} exceeds page bounds", i))?;

            let header_size_info = parse_varint(payload, 0)?;
            let header_size = usize::try_from(header_size_info.value)
                .context("Record header size exceeds usize")?;
            ensure!(
                header_size <= payload.len(),
                "Record header larger than payload"
            );

            let mut header_cursor = header_size_info.next;
            let mut value_offset = header_size;
            let mut record_type: Option<String> = None;
            let mut index_name: Option<String> = None;
            let mut table_name: Option<String> = None;
            let mut root_page: Option<u32> = None;
            let mut sql: Option<String> = None;
            let mut column_index = 0usize;

            while header_cursor < header_size {
                let serial_info = parse_varint(payload, header_cursor)?;
                header_cursor = serial_info.next;

                let length = serial_type_length(serial_info.value)?;
                let value_end = value_offset
                    .checked_add(length)
                    .context("Column value range overflow")?;
                let value_bytes = payload
                    .get(value_offset..value_end)
                    .with_context(|| format!("column {} exceeds payload bounds", column_index))?;

                match column_index {
                    0 if is_text_serial(serial_info.value) => {
                        record_type = Some(read_text(value_bytes)?);
                    }
                    1 if is_text_serial(serial_info.value) => {
                        index_name = Some(read_text(value_bytes)?);
                    }
                    2 if is_text_serial(serial_info.value) => {
                        table_name = Some(read_text(value_bytes)?);
                    }
                    3 => {
                        root_page = Some(read_root_page(serial_info.value, length, value_bytes)?);
                    }
                    4 if is_text_serial(serial_info.value) => {
                        sql = Some(read_text(value_bytes)?);
                    }
                    _ => {}
                }

                value_offset = value_end;
                column_index += 1;
            }

            if matches!(record_type.as_deref(), Some("index")) {
                if let (Some(name), Some(table), Some(root), Some(sql_text)) = (
                    index_name.clone(),
                    table_name.clone(),
                    root_page,
                    sql.clone(),
                ) {
                    let columns = parse_index_columns(&sql_text)?;
                    entries.push(IndexEntry {
                        name,
                        table_name: table,
                        root_page: root,
                        columns,
                    });
                }
            }
        }

        entries.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(entries)
    }

    pub fn find_index_for_column(&self, table: &str, column: &str) -> Result<Option<IndexEntry>> {
        let indexes = self.schema_indexes()?;
        for index in indexes {
            if index.table_name.eq_ignore_ascii_case(table)
                && index.columns.len() == 1
                && index.columns[0].eq_ignore_ascii_case(column)
            {
                return Ok(Some(index));
            }
        }
        Ok(None)
    }

    pub fn scan_index_eq(
        &mut self,
        root_page: u32,
        literal: &Literal,
        column_count: usize,
    ) -> Result<Vec<i64>> {
        ensure!(root_page >= 1, "Invalid root page: {}", root_page);
        let mut matches = Vec::new();
        self.scan_index_page(root_page, literal, column_count, &mut matches)?;
        Ok(matches)
    }

    // walk a single index page (leaf or interior) and collect rowids matching the literal key
    fn scan_index_page(
        &mut self,
        page_number: u32,
        literal: &Literal,
        column_count: usize,
        matches: &mut Vec<i64>,
    ) -> Result<()> {
        let page = self.read_page(page_number)?;
        let header_offset = self.btree_header_offset(page_number);
        let page_type = page
            .get(header_offset)
            .copied()
            .with_context(|| format!("index page {} missing header byte", page_number))?;

        let header_len = match page_type {
            0x0A => BTREE_HEADER_LEN,
            0x02 => BTREE_HEADER_LEN + 4,
            _ => bail!(
                "Unsupported index page type 0x{:02X} at page {}",
                page_type,
                page_number
            ),
        };

        let cell_count_offsets = (
            header_offset + BTREE_HEADER_CELL_COUNT_OFF.0,
            header_offset + BTREE_HEADER_CELL_COUNT_OFF.1,
        );
        let cell_count = usize::from(read_u16_be(&page, cell_count_offsets, "index cell count")?);

        let pointer_array_start = header_offset + header_len;

        match page_type {
            0x0A => {
                for i in 0..cell_count {
                    let pointer_index = pointer_array_start + i * CELL_POINTER_ENTRY_LEN;
                    let cell_offset_bytes = page
                        .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
                        .with_context(|| format!("index cell pointer {} out of range", i))?;
                    let cell_offset = usize::from(u16::from_be_bytes(
                        cell_offset_bytes
                            .try_into()
                            .context("Index cell pointer length mismatch")?,
                    ));

                    let payload_size_info = parse_varint(&page, cell_offset)?;
                    let payload_size = usize::try_from(payload_size_info.value)
                        .context("Index payload size exceeds usize")?;
                    let payload_start = payload_size_info.next;

                    let local_payload = self.index_local_payload_len(payload_size);
                    let payload_bytes =
                        self.read_index_payload(&page, payload_start, payload_size, local_payload)?;

                    let key_values = decode_index_key(&payload_bytes, column_count + 1)?;
                    if key_values.len() < column_count + 1 {
                        continue;
                    }

                    match compare_value_literal(&key_values[0], literal) {
                        Ordering::Less => continue,
                        Ordering::Greater => break,
                        Ordering::Equal => {
                            if let Some(Value::Integer(rowid)) = key_values.last() {
                                matches.push(*rowid);
                            }
                        }
                    }
                }
            }
            0x02 => {
                let mut prev_key: Option<Value> = None;
                for i in 0..cell_count {
                    let pointer_index = pointer_array_start + i * CELL_POINTER_ENTRY_LEN;
                    let cell_offset_bytes = page
                        .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
                        .with_context(|| format!("index cell pointer {} out of range", i))?;
                    let cell_offset = usize::from(u16::from_be_bytes(
                        cell_offset_bytes
                            .try_into()
                            .context("Index cell pointer length mismatch")?,
                    ));

                    let child_page = read_u32_be(&page, cell_offset, "index interior child page")?;
                    let payload_size_info = parse_varint(&page, cell_offset + 4)?;
                    let payload_size = usize::try_from(payload_size_info.value)
                        .context("Index payload size exceeds usize")?;
                    let payload_start = payload_size_info.next;
                    let local_payload = self.index_local_payload_len(payload_size);
                    let payload_bytes =
                        self.read_index_payload(&page, payload_start, payload_size, local_payload)?;

                    let key_values = decode_index_key(&payload_bytes, column_count)?;
                    if key_values.is_empty() {
                        continue;
                    }

                    let visit_child = match prev_key.as_ref() {
                        Some(prev) => {
                            compare_value_literal(prev, literal) != Ordering::Greater
                                && compare_value_literal(&key_values[0], literal) != Ordering::Less
                        }
                        None => compare_value_literal(&key_values[0], literal) != Ordering::Less,
                    };

                    if visit_child {
                        self.scan_index_page(child_page, literal, column_count, matches)?;
                    }

                    prev_key = Some(key_values[0].clone());
                }

                let visit_right = match prev_key.as_ref() {
                    Some(prev) => compare_value_literal(prev, literal) != Ordering::Greater,
                    None => true,
                };

                if visit_right {
                    let right_child_offset = header_offset + BTREE_HEADER_LEN;
                    let right_child =
                        read_u32_be(&page, right_child_offset, "index interior right child")?;
                    self.scan_index_page(right_child, literal, column_count, matches)?;
                }
            }
            _ => unreachable!(),
        }

        Ok(())
    }

    fn index_local_payload_len(&self, payload_size: usize) -> usize {
        let usable_size = self.page_size;
        let max_local = usable_size.saturating_sub(12);
        if payload_size <= max_local {
            payload_size
        } else {
            let min_local = ((usable_size.saturating_sub(12)) * 32 / 255).saturating_sub(23);
            let overflow = payload_size.saturating_sub(min_local);
            let divisor = usable_size.saturating_sub(4).max(1);
            min_local + (overflow % divisor)
        }
    }

    fn read_index_payload(
        &mut self,
        page: &[u8],
        payload_start: usize,
        payload_size: usize,
        local_payload: usize,
    ) -> Result<Vec<u8>> {
        let mut bytes = Vec::with_capacity(payload_size);
        bytes.extend_from_slice(
            page.get(payload_start..payload_start + local_payload)
                .with_context(|| "Index payload exceeds page bounds")?,
        );

        if payload_size > local_payload {
            let overflow_pointer_offset = payload_start + local_payload;
            let overflow_page =
                read_u32_be(page, overflow_pointer_offset, "index overflow pointer")?;
            let mut remaining = payload_size - local_payload;
            let mut next_page = overflow_page;

            while next_page != 0 && remaining > 0 {
                let overflow = self.read_page(next_page)?;
                if overflow.len() < 4 {
                    bail!("Index overflow page too small: {}", next_page);
                }
                let chunk = remaining.min(self.page_size.saturating_sub(4));
                bytes.extend_from_slice(&overflow[4..4 + chunk]);
                remaining -= chunk;
                next_page = read_u32_be(&overflow, 0, "index overflow chain")?;
            }

            if remaining != 0 {
                bail!("Index overflow chain ended prematurely");
            }
        }

        Ok(bytes)
    }

    pub fn fetch_table_row(
        &mut self,
        root_page: u32,
        target_rowid: i64,
        requested: &[RequestedColumn],
    ) -> Result<Option<Vec<Value>>> {
        ensure!(root_page >= 1, "Invalid root page: {}", root_page);
        self.fetch_table_row_recursive(root_page, target_rowid, requested)
    }

    // descend table b-tree until we find the leaf containing the target rowid
    fn fetch_table_row_recursive(
        &mut self,
        page_number: u32,
        target_rowid: i64,
        requested: &[RequestedColumn],
    ) -> Result<Option<Vec<Value>>> {
        let page = self.read_page(page_number)?;
        let header_offset = self.btree_header_offset(page_number);
        let page_type = page
            .get(header_offset)
            .copied()
            .with_context(|| format!("table page {} missing header byte", page_number))?;

        let header_len = match page_type {
            TABLE_LEAF_PAGE_FLAG => BTREE_HEADER_LEN,
            TABLE_INTERIOR_PAGE_FLAG => BTREE_HEADER_LEN + 4,
            _ => bail!(
                "Unsupported table page type 0x{:02X} at page {}",
                page_type,
                page_number
            ),
        };

        if page_type == TABLE_LEAF_PAGE_FLAG {
            let cell_count_offsets = (
                header_offset + BTREE_HEADER_CELL_COUNT_OFF.0,
                header_offset + BTREE_HEADER_CELL_COUNT_OFF.1,
            );
            let cell_count = usize::from(read_u16_be(
                &page,
                cell_count_offsets,
                "table leaf cell count",
            )?);
            let pointer_array_start = header_offset + header_len;

            for i in 0..cell_count {
                let pointer_index = pointer_array_start + i * CELL_POINTER_ENTRY_LEN;
                let cell_offset_bytes = page
                    .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
                    .with_context(|| format!("cell pointer {} out of range", i))?;
                let cell_offset = usize::from(u16::from_be_bytes(
                    cell_offset_bytes
                        .try_into()
                        .context("Cell pointer length mismatch")?,
                ));

                let payload_size_info = parse_varint(&page, cell_offset)?;
                let payload_size = usize::try_from(payload_size_info.value)
                    .context("Payload size exceeds usize")?;

                let rowid_info = parse_varint(&page, payload_size_info.next)?;
                let rowid = i64::try_from(rowid_info.value).context("rowid exceeds i64 range")?;

                let payload_start = rowid_info.next;
                let payload_end = payload_start
                    .checked_add(payload_size)
                    .context("Cell payload range overflow")?;
                let payload = page
                    .get(payload_start..payload_end)
                    .with_context(|| format!("Cell payload {} exceeds page bounds", i))?;

                if rowid == target_rowid {
                    let row_values = decode_table_row(payload, rowid, requested)?;
                    return Ok(Some(row_values));
                }
            }

            Ok(None)
        } else {
            let cell_count_offsets = (
                header_offset + BTREE_HEADER_CELL_COUNT_OFF.0,
                header_offset + BTREE_HEADER_CELL_COUNT_OFF.1,
            );
            let cell_count = usize::from(read_u16_be(
                &page,
                cell_count_offsets,
                "table interior cell count",
            )?);
            let pointer_array_start = header_offset + header_len;

            let mut prev_key: Option<i64> = None;
            for i in 0..cell_count {
                let pointer_index = pointer_array_start + i * CELL_POINTER_ENTRY_LEN;
                let cell_offset_bytes = page
                    .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
                    .with_context(|| format!("cell pointer {} out of range", i))?;
                let cell_offset = usize::from(u16::from_be_bytes(
                    cell_offset_bytes
                        .try_into()
                        .context("Cell pointer length mismatch")?,
                ));

                let child_page = read_u32_be(&page, cell_offset, "table interior child page")?;
                let rowid_info = parse_varint(&page, cell_offset + 4)?;
                let key_rowid = i64::try_from(rowid_info.value)
                    .context("table interior key exceeds i64 range")?;

                let visit_child = match prev_key {
                    Some(prev) => target_rowid > prev && target_rowid <= key_rowid,
                    None => target_rowid <= key_rowid,
                };

                if visit_child {
                    if let Some(row) =
                        self.fetch_table_row_recursive(child_page, target_rowid, requested)?
                    {
                        return Ok(Some(row));
                    }
                }

                prev_key = Some(key_rowid);
            }

            let right_child_offset = header_offset + BTREE_HEADER_LEN;
            let right_child = read_u32_be(&page, right_child_offset, "table interior right child")?;
            if let Some(last_key) = prev_key {
                if target_rowid > last_key {
                    return self.fetch_table_row_recursive(right_child, target_rowid, requested);
                }
            } else {
                return self.fetch_table_row_recursive(right_child, target_rowid, requested);
            }

            Ok(None)
        }
    }

    // seek to an arbitrary page and return its raw bytes, reusing cached page 1 when possible
    fn read_page(&mut self, page_number: u32) -> Result<Vec<u8>> {
        ensure!(page_number >= 1, "Invalid page number: {}", page_number);
        if page_number == 1 {
            return Ok(self.schema_page.clone());
        }

        let page_size_u64 = u64::try_from(self.page_size).context("page size exceeds u64")?;
        let offset = u64::from(page_number - 1)
            .checked_mul(page_size_u64)
            .context("Page offset overflow")?;

        self.file
            .seek(SeekFrom::Start(offset))
            .with_context(|| format!("seek page {} in {}", page_number, self.path.display()))?;

        let mut page = vec![0u8; self.page_size];
        self.file
            .read_exact(&mut page)
            .with_context(|| format!("read page {} of {}", page_number, self.path.display()))?;
        Ok(page)
    }

    // scan a table b-tree and return each requested column for every row
    pub fn select_rows(
        &mut self,
        root_page: u32,
        requested: &[RequestedColumn],
    ) -> Result<Vec<Vec<Value>>> {
        ensure!(root_page >= 1, "Invalid root page: {}", root_page);
        let mut rows = Vec::new();
        self.collect_rows(root_page, requested, &mut rows)?;
        Ok(rows)
    }

    // perform a full table scan, visiting every page in the table b-tree
    fn collect_rows(
        &mut self,
        page_number: u32,
        requested: &[RequestedColumn],
        rows: &mut Vec<Vec<Value>>,
    ) -> Result<()> {
        let page = self.read_page(page_number)?;
        let header_offset = self.btree_header_offset(page_number);
        let page_type = page
            .get(header_offset)
            .copied()
            .with_context(|| format!("page {} missing header byte", page_number))?;

        let header_len = match page_type {
            TABLE_LEAF_PAGE_FLAG => BTREE_HEADER_LEN,
            TABLE_INTERIOR_PAGE_FLAG => BTREE_HEADER_LEN + 4,
            _ => bail!(
                "Unsupported table page type 0x{:02X} at page {}",
                page_type,
                page_number
            ),
        };

        let cell_count_offsets = (
            header_offset + BTREE_HEADER_CELL_COUNT_OFF.0,
            header_offset + BTREE_HEADER_CELL_COUNT_OFF.1,
        );
        let cell_count = usize::from(read_u16_be(&page, cell_count_offsets, "table cell count")?);

        let pointer_array_start = header_offset + header_len;

        match page_type {
            TABLE_LEAF_PAGE_FLAG => {
                for i in 0..cell_count {
                    let pointer_index = pointer_array_start + i * CELL_POINTER_ENTRY_LEN;
                    let cell_offset_bytes = page
                        .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
                        .with_context(|| format!("cell pointer {} out of range", i))?;
                    let cell_offset = usize::from(u16::from_be_bytes(
                        cell_offset_bytes
                            .try_into()
                            .context("Cell pointer length mismatch")?,
                    ));

                    let payload_size_info = parse_varint(&page, cell_offset)?;
                    let payload_size = usize::try_from(payload_size_info.value)
                        .context("Payload size exceeds usize")?;

                    let rowid_info = parse_varint(&page, payload_size_info.next)?;
                    let payload_start = rowid_info.next;
                    let payload_end = payload_start
                        .checked_add(payload_size)
                        .context("Cell payload range overflow")?;
                    let payload = page
                        .get(payload_start..payload_end)
                        .with_context(|| format!("Cell payload {} exceeds page bounds", i))?;

                    let rowid_i64 =
                        i64::try_from(rowid_info.value).context("rowid exceeds i64 range")?;
                    let row_values = decode_table_row(payload, rowid_i64, requested)?;
                    rows.push(row_values);
                }
            }
            TABLE_INTERIOR_PAGE_FLAG => {
                for i in 0..cell_count {
                    let pointer_index = pointer_array_start + i * CELL_POINTER_ENTRY_LEN;
                    let cell_offset_bytes = page
                        .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
                        .with_context(|| format!("cell pointer {} out of range", i))?;
                    let cell_offset = usize::from(u16::from_be_bytes(
                        cell_offset_bytes
                            .try_into()
                            .context("Cell pointer length mismatch")?,
                    ));

                    let child_page = read_u32_be(&page, cell_offset, "table interior child page")?;
                    self.collect_rows(child_page, requested, rows)?;
                }

                let right_child_offset = header_offset + BTREE_HEADER_LEN;
                let right_child =
                    read_u32_be(&page, right_child_offset, "table interior right child")?;
                self.collect_rows(right_child, requested, rows)?;
            }
            _ => unreachable!(),
        }

        Ok(())
    }

    // count the number of cells on a table leaf page as a proxy for row count
    pub fn count_table_rows(&mut self, root_page: u32) -> Result<usize> {
        ensure!(root_page >= 1, "Invalid root page: {}", root_page);
        let page = self.read_page(root_page)?;
        let header_offset = self.btree_header_offset(root_page);
        ensure!(
            page.get(header_offset).copied() == Some(TABLE_LEAF_PAGE_FLAG),
            "Root page {} is not a table leaf page",
            root_page
        );
        let cell_count_offsets = (
            header_offset + BTREE_HEADER_CELL_COUNT_OFF.0,
            header_offset + BTREE_HEADER_CELL_COUNT_OFF.1,
        );
        let cell_count = usize::from(read_u16_be(
            &page,
            cell_count_offsets,
            "table leaf cell count",
        )?);
        Ok(cell_count)
    }
}

// helper to read two-byte big-endian integers with contextual errors
pub fn read_u16_be(data: &[u8], offsets: (usize, usize), label: &str) -> Result<u16> {
    let high = data
        .get(offsets.0)
        .copied()
        .with_context(|| format!("{}: missing high byte", label))?;
    let low = data
        .get(offsets.1)
        .copied()
        .with_context(|| format!("{}: missing low byte", label))?;
    Ok(u16::from_be_bytes([high, low]))
}

// read a big-endian u32 from the page at the provided offset
fn read_u32_be(data: &[u8], offset: usize, label: &str) -> Result<u32> {
    let bytes = data
        .get(offset..offset + 4)
        .with_context(|| format!("{}: missing 4-byte field", label))?;
    let array: [u8; 4] = bytes
        .try_into()
        .expect("slice length already checked to be 4 bytes");
    Ok(u32::from_be_bytes(array))
}

// thin wrapper that just decorates File::open with context
fn open_db(path: &Path) -> Result<File> {
    File::open(path).with_context(|| format!("open {}", path.display()))
}

// fetch the first 100 bytes of the database file which make up the file header
fn read_db_header(file: &mut File) -> Result<[u8; HEADER_LEN]> {
    let mut header = [0u8; HEADER_LEN];
    file.read_exact(&mut header)
        .context("read database header")?;
    Ok(header)
}

// convenience for turning UTF-8 payloads into owned strings
fn read_text(bytes: &[u8]) -> Result<String> {
    Ok(std::str::from_utf8(bytes)?.to_string())
}
