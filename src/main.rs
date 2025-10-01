use anyhow::{bail, ensure, Context, Result};
use std::convert::TryFrom;
use std::env;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

const HEADER_LEN: usize = 100;
const PAGE_SIZE_OFF: (usize, usize) = (16, 17);
const BTREE_HEADER_LEN: usize = 8;
const BTREE_HEADER_OFF: usize = HEADER_LEN;
const BTREE_HEADER_CELL_COUNT_OFF: (usize, usize) = (3, 4);
const CELL_POINTER_ENTRY_LEN: usize = 2;
const CELL_POINTER_ARRAY_OFF: usize = BTREE_HEADER_OFF + BTREE_HEADER_LEN;
const VARINT_MAX_BYTES: usize = 9;

fn main() -> Result<()> {
    let args = env::args_os().collect::<Vec<_>>();

    let db_path = args.get(1).context("Missing <database path>")?;
    let db_path = PathBuf::from(db_path);
    let command = args.get(2).context("Missing <command>")?;
    let command = command.to_str().context("Command must be valid UTF-8")?;

    match command {
        ".dbinfo" => {
            let mut file = open_db(&db_path)?;
            let header = read_db_header(&mut file)?;

            // The page size is stored at the 16th byte offset, using 2 bytes in big-endian order
            let page_size = read_u16_be(&header, PAGE_SIZE_OFF, "page size")?;

            let mut page_header = [0; BTREE_HEADER_LEN];
            file.read_exact(&mut page_header)
                .context("read b-tree page header")?;
            let number_of_tables = read_u16_be(
                &page_header,
                BTREE_HEADER_CELL_COUNT_OFF,
                "schema table count",
            )?;

            println!("database page size: {}", page_size);
            println!("number of tables: {}", number_of_tables);
        }
        ".tables" => {
            let tables = read_user_tables(&db_path)?;
            println!("{}", tables.join(" "));
        }
        _ => bail!("Missing or invalid command passed: {}", command),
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

fn read_user_tables(db_path: &Path) -> Result<Vec<String>> {
    let mut file = open_db(db_path)?;
    let header = read_db_header(&mut file)?;
    let page_size = usize::from(read_u16_be(&header, PAGE_SIZE_OFF, "page size")?);
    ensure!(page_size >= HEADER_LEN, "Invalid page size: {}", page_size);

    let mut page = vec![0u8; page_size];
    page[..HEADER_LEN].copy_from_slice(&header);
    file.read_exact(&mut page[HEADER_LEN..])
        .context("read first page body")?;

    let cell_count_offsets = (
        BTREE_HEADER_OFF + BTREE_HEADER_CELL_COUNT_OFF.0,
        BTREE_HEADER_OFF + BTREE_HEADER_CELL_COUNT_OFF.1,
    );
    let cell_count = usize::from(read_u16_be(
        &page,
        cell_count_offsets,
        "schema leaf cell count",
    )?);

    let mut tables = Vec::new();
    for i in 0..cell_count {
        let pointer_index = CELL_POINTER_ARRAY_OFF + i * CELL_POINTER_ENTRY_LEN;
        let cell_offset_bytes = page
            .get(pointer_index..pointer_index + CELL_POINTER_ENTRY_LEN)
            .with_context(|| format!("cell pointer {} out of range", i))?;
        let cell_offset = usize::from(u16::from_be_bytes(
            cell_offset_bytes
                .try_into()
                .context("Cell pointer length mismatch")?,
        ));

        let payload_size_info = parse_varint(&page, cell_offset)?;
        let payload_size =
            usize::try_from(payload_size_info.value).context("Payload size exceeds usize")?;

        let rowid_info = parse_varint(&page, payload_size_info.next)?;
        let payload_start = rowid_info.next;
        let payload_end = payload_start
            .checked_add(payload_size)
            .context("Cell payload range overflow")?;
        let payload = page
            .get(payload_start..payload_end)
            .with_context(|| format!("Cell payload {} exceeds page bounds", i))?;

        let header_size_info = parse_varint(payload, 0)?;
        let header_size =
            usize::try_from(header_size_info.value).context("Record header size exceeds usize")?;
        ensure!(
            header_size <= payload.len(),
            "Record header larger than payload"
        );

        let mut header_cursor = header_size_info.next;
        let mut value_offset = header_size;
        let mut record_type: Option<String> = None;
        let mut table_name: Option<String> = None;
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

            if column_index == 0 && is_text_serial(serial_info.value) {
                record_type = Some(read_text(value_bytes)?);
            } else if column_index == 2 && is_text_serial(serial_info.value) {
                table_name = Some(read_text(value_bytes)?);
            }

            value_offset = value_end;
            column_index += 1;
        }

        if matches!(record_type.as_deref(), Some("table")) {
            if let Some(name) = table_name {
                if !name.starts_with("sqlite_") {
                    tables.push(name);
                }
            }
        }
    }

    tables.sort();
    Ok(tables)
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
