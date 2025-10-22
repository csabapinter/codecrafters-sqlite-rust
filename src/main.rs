use anyhow::{bail, ensure, Context, Result};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::convert::TryFrom;
use std::env;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

// these are the constants from SQLite file format documentation
const HEADER_LEN: usize = 100;
const PAGE_SIZE_OFF: (usize, usize) = (16, 17);
const BTREE_HEADER_LEN: usize = 8;
const BTREE_HEADER_CELL_COUNT_OFF: (usize, usize) = (3, 4);
const CELL_POINTER_ENTRY_LEN: usize = 2;
const SCHEMA_BTREE_HEADER_OFF: usize = HEADER_LEN;
const SCHEMA_CELL_POINTER_ARRAY_OFF: usize = SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_LEN;
const VARINT_MAX_BYTES: usize = 9;
const TABLE_LEAF_PAGE_FLAG: u8 = 0x0D;
const TABLE_INTERIOR_PAGE_FLAG: u8 = 0x05;

// model one row inside sqlite_schema with the bits we need downstream
#[derive(Clone, Debug)]
struct SchemaEntry {
    tbl_name: String,
    root_page: u32,
    sql: Option<String>,
}

// wrapper around the database file with cached header state and helper methods
struct Database {
    file: File,
    page_size: usize,
    schema_page: Vec<u8>,
    path: PathBuf,
}

// capture the select list, target table, and optional where clause
#[derive(Debug)]
struct SelectQuery {
    columns: Vec<String>,
    table: String,
    filter: Option<Filter>,
}

// represent a simple equality filter column = literal
#[derive(Debug, Clone)]
struct Filter {
    column: String,
    value: Literal,
}

// describe a column pulled from the CREATE TABLE statement
#[derive(Debug, Clone)]
struct ColumnInfo {
    name: String,
    is_rowid_alias: bool,
}

// track column indices we need to decode for a row
#[derive(Debug, Clone, Copy)]
struct RequestedColumn {
    index: usize,
    is_rowid_alias: bool,
}

// metadata describing an index defined in sqlite_schema
#[derive(Debug, Clone)]
struct IndexEntry {
    name: String,
    table_name: String,
    root_page: u32,
    columns: Vec<String>,
}

#[derive(Debug, Clone, Copy)]
struct Varint {
    value: u64,
    next: usize,
}

// decoded cell value
#[derive(Debug, Clone)]
enum Value {
    Null,
    Integer(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

// this is the right hand side of the "WHERE column = value" clause
#[derive(Debug, Clone)]
enum Literal {
    Text(String),
    Integer(i64),
}

impl Database {
    // construct a Database by opening the file, reading the header, and caching page 1
    fn open(path: &Path) -> Result<Self> {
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

    fn page_size(&self) -> usize {
        self.page_size
    }

    // slice out the b-tree header that sits after the file header on page 1
    fn schema_header(&self) -> &[u8] {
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
    fn schema_entries(&self) -> Result<Vec<SchemaEntry>> {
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

            // traverse the header varints to capture the handful of fields we care about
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

    fn find_index_for_column(&self, table: &str, column: &str) -> Result<Option<IndexEntry>> {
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

    fn scan_index_eq(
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

    fn fetch_table_row(
        &mut self,
        root_page: u32,
        target_rowid: i64,
        requested: &[RequestedColumn],
    ) -> Result<Option<Vec<Value>>> {
        ensure!(root_page >= 1, "Invalid root page: {}", root_page);
        self.fetch_table_row_recursive(root_page, target_rowid, requested)
    }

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
    fn select_rows(
        &mut self,
        root_page: u32,
        requested: &[RequestedColumn],
    ) -> Result<Vec<Vec<Value>>> {
        ensure!(root_page >= 1, "Invalid root page: {}", root_page);
        let mut rows = Vec::new();
        self.collect_rows(root_page, requested, &mut rows)?;
        Ok(rows)
    }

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
    fn count_table_rows(&mut self, root_page: u32) -> Result<usize> {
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

fn main() -> Result<()> {
    let args = env::args_os().collect::<Vec<_>>();

    // first positional argument is the database path
    let db_path = args.get(1).context("Missing <database path>")?;
    let db_path = PathBuf::from(db_path);
    // second positional argument is either a dot command or a simple SELECT
    let command = args.get(2).context("Missing <command>")?;
    let command = command.to_str().context("Command must be valid UTF-8")?;

    // keep the database handle around for whichever command we execute
    let mut db = Database::open(&db_path)?;

    match command {
        ".dbinfo" => {
            // report the basic header info reused by the dot command stage
            let page_size = db.page_size();
            let number_of_tables = read_u16_be(
                db.schema_header(),
                BTREE_HEADER_CELL_COUNT_OFF,
                "schema table count",
            )?;

            println!("database page size: {}", page_size);
            println!("number of tables: {}", number_of_tables);
        }
        ".tables" => {
            // reuse cached schema entries and filter out internal sqlite_ tables
            let mut tables = db
                .schema_entries()?
                .into_iter()
                .filter(|entry| !entry.tbl_name.starts_with("sqlite_"))
                .map(|entry| entry.tbl_name)
                .collect::<Vec<_>>();
            tables.sort();
            println!("{}", tables.join(" "));
        }
        _ => {
            // handle SELECT COUNT(*) queries
            if let Some(table_name) = parse_count_query(command) {
                let entry = db
                    .schema_entries()?
                    .into_iter()
                    .find(|schema| schema.tbl_name.eq_ignore_ascii_case(&table_name))
                    .with_context(|| format!("table '{}' not found", table_name))?;
                let count = db.count_table_rows(entry.root_page)?;
                println!("{}", count);
            // interpret basic SELECT column queries
            } else if let Some(query) = parse_select_query(command) {
                let SelectQuery {
                    columns: select_columns,
                    table: table_name,
                    filter,
                } = query;

                let entry = db
                    .schema_entries()?
                    .into_iter()
                    .find(|schema| schema.tbl_name.eq_ignore_ascii_case(&table_name))
                    .with_context(|| format!("table '{}' not found", table_name))?;
                let sql = entry
                    .sql
                    .as_deref()
                    .context("table schema missing SQL definition")?;
                // parse the CREATE TABLE statement to learn column ordering
                let columns = parse_table_columns(sql)?;

                let mut requested_columns = Vec::<RequestedColumn>::new();
                let mut index_positions: HashMap<usize, usize> = HashMap::new();
                let mut select_positions = Vec::with_capacity(select_columns.len());

                for column in &select_columns {
                    let (index, info) = columns
                        .iter()
                        .enumerate()
                        .find(|(_, info)| info.name.eq_ignore_ascii_case(column))
                        .with_context(|| {
                            format!(
                                "column '{}' not found in table '{}'",
                                column, entry.tbl_name
                            )
                        })?;
                    let pos = *index_positions.entry(index).or_insert_with(|| {
                        let pos = requested_columns.len();
                        requested_columns.push(RequestedColumn {
                            index,
                            is_rowid_alias: info.is_rowid_alias,
                        });
                        pos
                    });
                    select_positions.push(pos);
                }

                let mut filter_info: Option<(usize, Literal)> = None;
                if let Some(ref filter_clause) = filter {
                    let (index, info) = columns
                        .iter()
                        .enumerate()
                        .find(|(_, info)| info.name.eq_ignore_ascii_case(&filter_clause.column))
                        .with_context(|| {
                            format!(
                                "column '{}' not found in table '{}'",
                                filter_clause.column, entry.tbl_name
                            )
                        })?;
                    let pos = *index_positions.entry(index).or_insert_with(|| {
                        let pos = requested_columns.len();
                        requested_columns.push(RequestedColumn {
                            index,
                            is_rowid_alias: info.is_rowid_alias,
                        });
                        pos
                    });
                    filter_info = Some((pos, filter_clause.value.clone()));
                }

                let mut rows: Vec<Vec<Value>> = Vec::new();
                let mut used_index = false;

                if let Some(ref filter_clause) = filter {
                    if let Some(index_entry) =
                        db.find_index_for_column(&table_name, &filter_clause.column)?
                    {
                        if index_entry.columns.len() == 1 {
                            let rowids = db.scan_index_eq(
                                index_entry.root_page,
                                &filter_clause.value,
                                index_entry.columns.len(),
                            )?;
                            for rowid in rowids {
                                if let Some(row) =
                                    db.fetch_table_row(entry.root_page, rowid, &requested_columns)?
                                {
                                    rows.push(row);
                                }
                            }
                            used_index = true;
                        }
                    }
                }

                if !used_index {
                    rows = db.select_rows(entry.root_page, &requested_columns)?;
                }

                for row in rows.into_iter() {
                    if let Some((filter_pos, literal)) = filter_info.as_ref() {
                        if !value_matches_literal(&row[*filter_pos], literal) {
                            continue;
                        }
                    }

                    let mut rendered_cells = Vec::with_capacity(select_positions.len());
                    for &pos in &select_positions {
                        rendered_cells.push(value_to_string(&row[pos]));
                    }
                    println!("{}", rendered_cells.join("|"));
                }
            } else {
                bail!("Missing or invalid command passed: {}", command);
            }
        }
    }

    Ok(())
}

// helper to read two-byte big-endian integers with contextual errors
fn read_u16_be(data: &[u8], offsets: (usize, usize), label: &str) -> Result<u16> {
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

// convert SQLite serial type codes into payload lengths per the file format table
fn serial_type_length(serial: u64) -> Result<usize> {
    let length = match serial {
        0 => 0,
        1 => 1,
        2 => 2,
        3 => 3,
        4 => 4,
        5 => 6,
        6 | 7 => 8,
        8 => 0,
        9 => 0,
        10 | 11 => bail!("Reserved serial type: {}", serial),
        s if s >= 12 && s % 2 == 0 => usize::try_from((s - 12) / 2)?,
        s if s >= 13 => usize::try_from((s - 13) / 2)?,
        _ => bail!("Unknown serial type: {}", serial),
    };

    Ok(length)
}

// identify the set of serial values that encode text
fn is_text_serial(serial: u64) -> bool {
    serial >= 13 && serial % 2 == 1
}

// convenience for turning UTF-8 payloads into owned strings
fn read_text(bytes: &[u8]) -> Result<String> {
    Ok(std::str::from_utf8(bytes)?.to_string())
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

// read a varint from the given offset, enforcing the 9-byte limit
fn parse_varint(data: &[u8], start: usize) -> Result<Varint> {
    let mut value = 0u64;
    let mut position = start;
    for i in 0..VARINT_MAX_BYTES {
        let byte = data
            .get(position)
            .copied()
            .with_context(|| format!("read varint: byte {} missing", position))?;
        position += 1;

        if i == VARINT_MAX_BYTES - 1 {
            value = (value << 8) | u64::from(byte);
            return Ok(Varint {
                value,
                next: position,
            });
        }

        value = (value << 7) | u64::from(byte & 0x7F);
        if byte & 0x80 == 0 {
            return Ok(Varint {
                value,
                next: position,
            });
        }
    }

    bail!("Varint is too long");
}

// parse the record header once and pull multiple column values by index
fn read_columns_from_payload(payload: &[u8], column_indices: &[usize]) -> Result<Vec<Value>> {
    if column_indices.is_empty() {
        return Ok(Vec::new());
    }

    let header_size_info = parse_varint(payload, 0)?;
    let header_size =
        usize::try_from(header_size_info.value).context("Record header size exceeds usize")?;
    ensure!(
        header_size <= payload.len(),
        "Record header larger than payload"
    );

    let mut header_cursor = header_size_info.next;
    let mut value_offset = header_size;
    // collect serial type codes and byte ranges so we can answer arbitrary column lookups
    let mut serial_codes = Vec::new();
    let mut value_ranges = Vec::new();
    let mut column_index = 0usize;

    while header_cursor < header_size {
        let serial_info = parse_varint(payload, header_cursor)?;
        header_cursor = serial_info.next;

        let length = serial_type_length(serial_info.value)?;
        let value_end = value_offset
            .checked_add(length)
            .context("Column value range overflow")?;
        // just touching the slice validates bounds without cloning the data yet
        payload
            .get(value_offset..value_end)
            .with_context(|| format!("column {} exceeds payload bounds", column_index))?;

        serial_codes.push(serial_info.value);
        value_ranges.push((value_offset, value_end));

        value_offset = value_end;
        column_index += 1;
    }

    // bail early if any requested column is beyond the number of columns in the record
    if let Some(max_index) = column_indices.iter().copied().max() {
        ensure!(
            max_index < serial_codes.len(),
            "Column index {} out of bounds",
            max_index
        );
    }

    // now decode each requested column in order and return the values in a flat Vec
    let mut values = Vec::with_capacity(column_indices.len());
    for &index in column_indices {
        let (start, end) = value_ranges[index];
        let value_bytes = &payload[start..end];
        values.push(decode_value(serial_codes[index], value_bytes)?);
    }

    Ok(values)
}

// decode a table row payload and populate the requested columns, including rowid aliases
fn decode_table_row(
    payload: &[u8],
    rowid: i64,
    requested: &[RequestedColumn],
) -> Result<Vec<Value>> {
    let mut row_values = vec![Value::Null; requested.len()];

    let mut payload_indices = Vec::new();
    let mut payload_positions = Vec::new();
    for (pos, req) in requested.iter().enumerate() {
        if !req.is_rowid_alias {
            payload_indices.push(req.index);
            payload_positions.push(pos);
        }
    }

    if !payload_indices.is_empty() {
        let payload_values = read_columns_from_payload(payload, &payload_indices)?;
        for (value, pos) in payload_values
            .into_iter()
            .zip(payload_positions.into_iter())
        {
            row_values[pos] = value;
        }
    }

    if requested.iter().any(|req| req.is_rowid_alias) {
        for (pos, req) in requested.iter().enumerate() {
            if req.is_rowid_alias {
                row_values[pos] = Value::Integer(rowid);
            }
        }
    }

    Ok(row_values)
}

// decode the complete key stored in an index payload
fn decode_index_key(payload: &[u8], column_count: usize) -> Result<Vec<Value>> {
    if column_count == 0 {
        return Ok(Vec::new());
    }
    let indices: Vec<usize> = (0..column_count).collect();
    read_columns_from_payload(payload, &indices)
}

// translate a serial type plus raw bytes into a typed Value
fn decode_value(serial: u64, bytes: &[u8]) -> Result<Value> {
    let value = match serial {
        0 => Value::Null,
        1..=6 => Value::Integer(decode_signed_integer(bytes)),
        7 => {
            ensure!(bytes.len() == 8, "Floating point value must be 8 bytes");
            let array: [u8; 8] = bytes
                .try_into()
                .expect("length already validated to 8 bytes");
            Value::Float(f64::from_bits(u64::from_be_bytes(array)))
        }
        8 => Value::Integer(0),
        9 => Value::Integer(1),
        s if s >= 12 && s % 2 == 0 => Value::Blob(bytes.to_vec()),
        s if s >= 13 => {
            let text = std::str::from_utf8(bytes).context("Invalid UTF-8 in text value")?;
            Value::Text(text.to_string())
        }
        _ => bail!("Unsupported serial type {}", serial),
    };
    Ok(value)
}

// SQLite integers are stored big-endian with sign extension handled manually here
fn decode_signed_integer(bytes: &[u8]) -> i64 {
    let mut value = 0i64;
    for &b in bytes {
        value = (value << 8) | i64::from(b);
    }
    let shift = (8 - bytes.len()) * 8;
    (value << shift) >> shift
}

// render values into user-facing strings the same way sqlite3 CLI would
fn value_to_string(value: &Value) -> String {
    match value {
        Value::Null => "NULL".to_string(),
        Value::Integer(i) => i.to_string(),
        Value::Float(f) => {
            let mut s = f.to_string();
            if s.contains('.') {
                while s.ends_with('0') {
                    s.pop();
                }
                if s.ends_with('.') {
                    s.push('0');
                }
            }
            s
        }
        Value::Text(s) => s.clone(),
        Value::Blob(bytes) => bytes.iter().map(|b| format!("{:02x}", b)).collect(),
    }
}

// parse the rootpage column which is stored as a small integer within sqlite_schema
fn read_root_page(serial: u64, length: usize, bytes: &[u8]) -> Result<u32> {
    ensure!(bytes.len() == length, "Root page length mismatch");

    let value = match serial {
        1..=6 => bytes.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)),
        8 => 0,
        9 => 1,
        _ => bail!("Unsupported serial type {} for root page", serial),
    };

    u32::try_from(value).context("Root page exceeds u32")
}

// very small ad-hoc parser that recognizes select count(*) from table
fn parse_count_query(query: &str) -> Option<String> {
    let parts: Vec<_> = query.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    if !parts[0].eq_ignore_ascii_case("SELECT") {
        return None;
    }
    if !parts[1].eq_ignore_ascii_case("COUNT(*)") {
        return None;
    }
    if !parts[2].eq_ignore_ascii_case("FROM") {
        return None;
    }
    let table = normalize_identifier(parts[3]);
    if table.is_empty() {
        return None;
    }
    Some(table)
}

// recognize select <column> from <table> while ignoring count(*) which is handled elsewhere
fn parse_select_query(query: &str) -> Option<SelectQuery> {
    let parts: Vec<_> = query.split_whitespace().collect();
    if parts.len() < 4 {
        return None;
    }
    if !parts[0].eq_ignore_ascii_case("SELECT") {
        return None;
    }
    if parts[1].eq_ignore_ascii_case("COUNT(*)") {
        return None;
    }

    let from_index = parts
        .iter()
        .position(|token| token.eq_ignore_ascii_case("FROM"))?;
    if from_index < 2 {
        return None;
    }

    let where_index = parts
        .iter()
        .position(|token| token.eq_ignore_ascii_case("WHERE"));

    let table_token_index = from_index + 1;
    let table_token = parts.get(table_token_index)?;
    let table = normalize_identifier(table_token);
    if table.is_empty() {
        return None;
    }

    if from_index <= 1 {
        return None;
    }
    // glue tokens between select and from back into the original comma-separated list
    let column_tokens = &parts[1..from_index];
    let column_spec = column_tokens.join(" ");
    let columns = column_spec
        .split(',')
        .map(normalize_identifier)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>();
    if columns.is_empty() {
        return None;
    }

    let filter = where_index.and_then(|idx| parse_where_clause(&parts[idx + 1..]));

    Some(SelectQuery {
        columns,
        table,
        filter,
    })
}

// split a CREATE TABLE statement, returning column metadata in declaration order
fn parse_table_columns(sql: &str) -> Result<Vec<ColumnInfo>> {
    let create_upper = sql.trim_start();
    ensure!(
        create_upper
            .to_ascii_uppercase()
            .starts_with("CREATE TABLE"),
        "SQL definition is not a CREATE TABLE statement"
    );

    let open_paren = sql
        .find('(')
        .context("CREATE TABLE statement missing opening parenthesis")?;
    let mut depth = 0usize;
    let mut close_paren = None;
    for (idx, ch) in sql.char_indices().skip(open_paren + 1) {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    close_paren = Some(idx);
                    break;
                } else {
                    depth -= 1;
                }
            }
            _ => {}
        }
    }

    let close_paren = close_paren.context("CREATE TABLE statement missing closing parenthesis")?;
    let content = &sql[open_paren + 1..close_paren];

    let mut columns = Vec::new();
    let mut current = String::new();
    let mut inner_depth = 0usize;
    for ch in content.chars() {
        match ch {
            '(' => {
                inner_depth += 1;
                current.push(ch);
            }
            ')' => {
                if inner_depth > 0 {
                    inner_depth -= 1;
                }
                current.push(ch);
            }
            ',' if inner_depth == 0 => {
                if let Some(info) = parse_column_def(&current)? {
                    columns.push(info);
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }

    if let Some(info) = parse_column_def(&current)? {
        columns.push(info);
    }

    Ok(columns)
}

// interpret one column definition, filtering out table-level constraints we don’t support here
fn parse_column_def(def: &str) -> Result<Option<ColumnInfo>> {
    let trimmed = def.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut tokens = trimmed.split_whitespace();
    let first = tokens.next().unwrap_or("");
    if is_table_constraint(first) {
        return Ok(None);
    }
    let name = normalize_identifier(first);

    let remainder = trimmed[first.len()..].trim();
    let remainder_tokens: Vec<String> = remainder
        .split_whitespace()
        .map(|tok| tok.trim_matches(|c: char| c == ',' || c == '(' || c == ')'))
        .filter(|tok| !tok.is_empty())
        .map(|tok| tok.to_string())
        .collect();
    let upper_tokens: Vec<String> = remainder_tokens
        .iter()
        .map(|tok| tok.to_ascii_uppercase())
        .collect();

    let mut is_rowid_alias = false;
    if let Some(first_type) = upper_tokens.get(0) {
        if first_type == "INTEGER" {
            for window in upper_tokens.windows(2) {
                if window[0] == "PRIMARY" && window[1] == "KEY" {
                    is_rowid_alias = true;
                    break;
                }
            }
        }
    }

    Ok(Some(ColumnInfo {
        name,
        is_rowid_alias,
    }))
}

// parse the column list from a CREATE INDEX statement
fn parse_index_columns(sql: &str) -> Result<Vec<String>> {
    let open_paren = sql
        .find('(')
        .context("CREATE INDEX statement missing opening parenthesis")?;
    let close_paren = sql
        .rfind(')')
        .context("CREATE INDEX statement missing closing parenthesis")?;
    let inner = &sql[open_paren + 1..close_paren];
    let columns = inner
        .split(',')
        .map(normalize_identifier)
        .filter(|name| !name.is_empty())
        .collect::<Vec<_>>();
    Ok(columns)
}

// SQLite allows table constraints after the column list; skip those tokens
fn is_table_constraint(token: &str) -> bool {
    let upper = token.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "FOREIGN" | "CHECK"
    )
}

// normalize identifiers by removing quotes/brackets and trimming trailing semicolons
fn normalize_identifier(token: &str) -> String {
    let trimmed = token.trim().trim_end_matches(';');
    let stripped_quotes = trimmed.trim_matches(|c| c == '"' || c == '\'' || c == '`');
    if let Some(stripped) = stripped_quotes
        .strip_prefix('[')
        .and_then(|s| s.strip_suffix(']'))
    {
        stripped.trim().to_string()
    } else {
        stripped_quotes.trim().to_string()
    }
}

// parse a trivial where clause of the form column = literal
fn parse_where_clause(tokens: &[&str]) -> Option<Filter> {
    if tokens.is_empty() {
        return None;
    }
    let clause = tokens.join(" ");
    let mut parts = clause.splitn(2, '=');
    let column_part = parts.next()?.trim();
    let value_part = parts.next()?.trim();
    if column_part.is_empty() || value_part.is_empty() {
        return None;
    }
    let column = normalize_identifier(column_part);
    if column.is_empty() {
        return None;
    }
    let value = parse_literal(value_part)?;
    Some(Filter { column, value })
}

// convert a literal token into a strongly typed literal
fn parse_literal(token: &str) -> Option<Literal> {
    let mut trimmed = token.trim();
    if trimmed.ends_with(';') {
        trimmed = trimmed[..trimmed.len() - 1].trim_end();
    }

    if trimmed.len() >= 2 {
        if trimmed.starts_with('\'') && trimmed.ends_with('\'') {
            let inner = &trimmed[1..trimmed.len() - 1];
            let text = inner.replace("''", "'");
            return Some(Literal::Text(text));
        }
        if trimmed.starts_with('"') && trimmed.ends_with('"') {
            let inner = &trimmed[1..trimmed.len() - 1];
            let text = inner.replace("\"\"", "\"");
            return Some(Literal::Text(text));
        }
    }

    if let Ok(num) = trimmed.parse::<i64>() {
        return Some(Literal::Integer(num));
    }

    if trimmed.is_empty() {
        None
    } else {
        Some(Literal::Text(trimmed.to_string()))
    }
}

fn compare_value_literal(value: &Value, literal: &Literal) -> Ordering {
    match (value, literal) {
        (Value::Text(actual), Literal::Text(expected)) => actual.cmp(expected),
        (Value::Integer(actual), Literal::Integer(expected)) => actual.cmp(expected),
        (Value::Float(actual), Literal::Integer(expected)) => actual
            .partial_cmp(&(*expected as f64))
            .unwrap_or(Ordering::Less),
        (Value::Integer(actual), Literal::Text(expected)) => actual.to_string().cmp(expected),
        (Value::Float(_), Literal::Text(expected)) => value_to_string(value).cmp(expected),
        (Value::Text(actual), Literal::Integer(expected)) => match actual.parse::<i64>() {
            Ok(parsed) => parsed.cmp(expected),
            Err(_) => actual.cmp(&expected.to_string()),
        },
        (Value::Blob(bytes), Literal::Text(expected)) => {
            let blob_string: String = bytes.iter().map(|b| format!("{:02x}", b)).collect();
            blob_string.cmp(expected)
        }
        _ => Ordering::Less,
    }
}

// check whether a decoded value satisfies the literal equality predicate
fn value_matches_literal(value: &Value, literal: &Literal) -> bool {
    compare_value_literal(value, literal) == Ordering::Equal
}
