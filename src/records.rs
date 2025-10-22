use anyhow::{bail, ensure, Context, Result};
use std::cmp::Ordering;

use crate::schema::RequestedColumn;

// decoded cell value
#[derive(Debug, Clone)]
pub enum Value {
    Null,
    Integer(i64),
    Float(f64),
    Text(String),
    Blob(Vec<u8>),
}

// this is the right hand side of the "WHERE column = value" clause
#[derive(Debug, Clone)]
pub enum Literal {
    Text(String),
    Integer(i64),
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Varint {
    pub(crate) value: u64,
    pub(crate) next: usize,
}

// read a varint from the given offset, enforcing the 9-byte limit
pub(crate) fn parse_varint(data: &[u8], start: usize) -> Result<Varint> {
    let mut value = 0u64;
    let mut position = start;
    for i in 0..9 {
        let byte = data
            .get(position)
            .copied()
            .with_context(|| format!("read varint: byte {} missing", position))?;
        position += 1;

        if i == 8 {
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

// convert SQLite serial type codes into payload lengths per the file format table
pub(crate) fn serial_type_length(serial: u64) -> Result<usize> {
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
pub(crate) fn is_text_serial(serial: u64) -> bool {
    serial >= 13 && serial % 2 == 1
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

    if let Some(max_index) = column_indices.iter().copied().max() {
        // bail early if any requested column is beyond the number of columns in the record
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
pub(crate) fn decode_table_row(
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
pub(crate) fn decode_index_key(payload: &[u8], column_count: usize) -> Result<Vec<Value>> {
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
pub fn value_to_string(value: &Value) -> String {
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

pub(crate) fn compare_value_literal(value: &Value, literal: &Literal) -> Ordering {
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
pub fn value_matches_literal(value: &Value, literal: &Literal) -> bool {
    compare_value_literal(value, literal) == Ordering::Equal
}
