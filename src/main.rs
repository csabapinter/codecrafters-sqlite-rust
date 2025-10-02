use anyhow::{bail, ensure, Context, Result};
use std::convert::TryFrom;
use std::env;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

const HEADER_LEN: usize = 100;
const PAGE_SIZE_OFF: (usize, usize) = (16, 17);
const BTREE_HEADER_LEN: usize = 8;
const BTREE_HEADER_CELL_COUNT_OFF: (usize, usize) = (3, 4);
const CELL_POINTER_ENTRY_LEN: usize = 2;
const SCHEMA_BTREE_HEADER_OFF: usize = HEADER_LEN;
const SCHEMA_CELL_POINTER_ARRAY_OFF: usize = SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_LEN;
const VARINT_MAX_BYTES: usize = 9;
const TABLE_LEAF_PAGE_FLAG: u8 = 0x0D;

struct SchemaEntry {
    tbl_name: String,
    root_page: u32,
}

struct Database {
    file: File,
    page_size: usize,
    schema_page: Vec<u8>,
    path: PathBuf,
}

impl Database {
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

    fn schema_header(&self) -> &[u8] {
        &self.schema_page[SCHEMA_BTREE_HEADER_OFF..SCHEMA_BTREE_HEADER_OFF + BTREE_HEADER_LEN]
    }

    fn schema_entries(&self) -> Result<Vec<SchemaEntry>> {
        ensure!(
            self.schema_page
                .get(SCHEMA_BTREE_HEADER_OFF)
                .copied()
                == Some(TABLE_LEAF_PAGE_FLAG),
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
            let payload_size = usize::try_from(payload_size_info.value)
                .context("Payload size exceeds usize")?;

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
            ensure!(header_size <= payload.len(), "Record header larger than payload");

            let mut header_cursor = header_size_info.next;
            let mut value_offset = header_size;
            let mut record_type: Option<String> = None;
            let mut table_name: Option<String> = None;
            let mut root_page: Option<u32> = None;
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
                    2 if is_text_serial(serial_info.value) => {
                        table_name = Some(read_text(value_bytes)?);
                    }
                    3 => {
                        root_page = Some(read_root_page(serial_info.value, length, value_bytes)?);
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
                    });
                }
            }
        }

        entries.sort_by(|a, b| a.tbl_name.cmp(&b.tbl_name));
        Ok(entries)
    }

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

    fn count_table_rows(&mut self, root_page: u32) -> Result<usize> {
        ensure!(root_page >= 1, "Invalid root page: {}", root_page);
        let page = self.read_page(root_page)?;
        ensure!(
            page.first().copied() == Some(TABLE_LEAF_PAGE_FLAG),
            "Root page {} is not a table leaf page",
            root_page
        );
        let cell_count = usize::from(read_u16_be(
            &page,
            BTREE_HEADER_CELL_COUNT_OFF,
            "table leaf cell count",
        )?);
        Ok(cell_count)
    }
}

fn main() -> Result<()> {
    let args = env::args_os().collect::<Vec<_>>();

    let db_path = args.get(1).context("Missing <database path>")?;
    let db_path = PathBuf::from(db_path);
    let command = args.get(2).context("Missing <command>")?;
    let command = command.to_str().context("Command must be valid UTF-8")?;

    let mut db = Database::open(&db_path)?;

    match command {
        ".dbinfo" => {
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
            if let Some(table_name) = parse_count_query(command) {
                let entry = db
                    .schema_entries()?
                    .into_iter()
                    .find(|schema| schema.tbl_name == table_name)
                    .with_context(|| format!("table '{}' not found", table_name))?;
                let count = db.count_table_rows(entry.root_page)?;
                println!("{}", count);
            } else {
                bail!("Missing or invalid command passed: {}", command);
            }
        }
    }

    Ok(())
}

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

fn is_text_serial(serial: u64) -> bool {
    serial >= 13 && serial % 2 == 1
}

fn read_text(bytes: &[u8]) -> Result<String> {
    Ok(std::str::from_utf8(bytes)?.to_string())
}

fn open_db(path: &Path) -> Result<File> {
    File::open(path).with_context(|| format!("open {}", path.display()))
}

fn read_db_header(file: &mut File) -> Result<[u8; HEADER_LEN]> {
    let mut header = [0u8; HEADER_LEN];
    file.read_exact(&mut header)
        .context("read database header")?;
    Ok(header)
}

#[derive(Debug, Clone, Copy)]
struct Varint {
    value: u64,
    next: usize,
}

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

fn read_root_page(serial: u64, length: usize, bytes: &[u8]) -> Result<u32> {
    ensure!(bytes.len() == length, "Root page length mismatch");

    let value = match serial {
        1..=6 => bytes
            .iter()
            .fold(0u64, |acc, &b| (acc << 8) | u64::from(b)),
        8 => 0,
        9 => 1,
        _ => bail!("Unsupported serial type {} for root page", serial),
    };

    u32::try_from(value).context("Root page exceeds u32")
}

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
    let table = parts[3].trim_end_matches(';');
    if table.is_empty() {
        return None;
    }
    Some(table.to_string())
}
