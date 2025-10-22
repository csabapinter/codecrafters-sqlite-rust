use anyhow::{bail, ensure, Context, Result};

// model one row inside sqlite_schema with the bits we need downstream
#[derive(Clone, Debug)]
pub struct SchemaEntry {
    pub tbl_name: String,
    pub root_page: u32,
    pub sql: Option<String>,
}

// metadata describing an index defined in sqlite_schema
#[derive(Debug, Clone)]
pub struct IndexEntry {
    pub name: String,
    pub table_name: String,
    pub root_page: u32,
    pub columns: Vec<String>,
}

// describe a column pulled from the CREATE TABLE statement
#[derive(Debug, Clone)]
pub struct ColumnInfo {
    pub name: String,
    pub is_rowid_alias: bool,
}

// track column indices we need to decode for a row
#[derive(Debug, Clone, Copy)]
pub struct RequestedColumn {
    pub index: usize,
    pub is_rowid_alias: bool,
}

// split a CREATE TABLE statement, returning column metadata in declaration order
pub fn parse_table_columns(sql: &str) -> Result<Vec<ColumnInfo>> {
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

// parse the column list from a CREATE INDEX statement
pub fn parse_index_columns(sql: &str) -> Result<Vec<String>> {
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

// normalize identifiers by removing quotes/brackets and trimming trailing semicolons
pub fn normalize_identifier(token: &str) -> String {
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

// parse the rootpage column which is stored as a small integer within sqlite_schema
pub fn read_root_page(serial: u64, length: usize, bytes: &[u8]) -> Result<u32> {
    ensure!(bytes.len() == length, "Root page length mismatch");

    let value = match serial {
        1..=6 => bytes.iter().fold(0u64, |acc, &b| (acc << 8) | u64::from(b)),
        8 => 0,
        9 => 1,
        _ => bail!("Unsupported serial type {} for root page", serial),
    };

    u32::try_from(value).context("Root page exceeds u32")
}

// interpret one column definition, filtering out table-level constraints we don’t support here
fn parse_column_def(def: &str) -> Result<Option<ColumnInfo>> {
    let trimmed = def.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let mut tokens = trimmed.split_whitespace();
    let first = tokens.next().unwrap_or("");
    // SQLite allows table constraints after the column list; skip those tokens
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

fn is_table_constraint(token: &str) -> bool {
    let upper = token.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "CONSTRAINT" | "PRIMARY" | "UNIQUE" | "FOREIGN" | "CHECK"
    )
}
