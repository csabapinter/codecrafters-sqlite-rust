use anyhow::{bail, ensure, Context, Result};

use crate::sql::tokenizer::{Token, Tokenizer};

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

    let content = extract_parenthesized_content(sql, "CREATE TABLE")?;

    let mut columns = Vec::new();
    for tokens in DefinitionIterator::new(content) {
        if let Some(info) = parse_column_def(&tokens)? {
            columns.push(info);
        }
    }

    Ok(columns)
}

// parse the column list from a CREATE INDEX statement
pub fn parse_index_columns(sql: &str) -> Result<Vec<String>> {
    let inner = extract_parenthesized_content(sql, "CREATE INDEX")?;
    let mut columns = Vec::new();

    for tokens in DefinitionIterator::new(inner) {
        if let Some(name) = tokens.iter().find_map(|token| match token {
            Token::Identifier(text) | Token::Keyword(text) => Some(normalize_identifier(text)),
            Token::QuotedIdentifier(text) => Some(text.trim().to_string()),
            _ => None,
        }) {
            if !name.is_empty() {
                columns.push(name);
            }
        }
    }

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
fn parse_column_def(tokens: &[Token]) -> Result<Option<ColumnInfo>> {
    if tokens.is_empty() {
        return Ok(None);
    }

    if is_table_constraint_tokens(tokens) {
        return Ok(None);
    }

    let name = match tokens.first().unwrap() {
        Token::Identifier(text) | Token::Keyword(text) => normalize_identifier(text),
        Token::QuotedIdentifier(text) => text.trim().to_string(),
        _ => return Ok(None),
    };

    let mut first_type_checked = false;
    let mut first_is_integer = false;
    let mut prev_was_primary = false;
    let mut has_primary_key = false;

    for token in tokens.iter().skip(1) {
        if let Some(text) = token_text(token) {
            if !first_type_checked {
                first_is_integer = text.eq_ignore_ascii_case("INTEGER");
                first_type_checked = true;
            }
            if prev_was_primary && text.eq_ignore_ascii_case("KEY") {
                has_primary_key = true;
            }
            prev_was_primary = text.eq_ignore_ascii_case("PRIMARY");
        }
    }

    Ok(Some(ColumnInfo {
        name,
        is_rowid_alias: first_is_integer && has_primary_key,
    }))
}

fn is_table_constraint_tokens(tokens: &[Token]) -> bool {
    if tokens.is_empty() {
        return false;
    }

    if matches_keyword(&tokens[0], "CONSTRAINT") {
        return true;
    }

    if matches_keyword(&tokens[0], "PRIMARY") {
        return tokens
            .get(1)
            .map(|token| matches_keyword(token, "KEY"))
            .unwrap_or(false);
    }

    if matches_keyword(&tokens[0], "UNIQUE") {
        return true;
    }

    if matches_keyword(&tokens[0], "FOREIGN") {
        return tokens
            .get(1)
            .map(|token| matches_keyword(token, "KEY"))
            .unwrap_or(false);
    }

    matches_keyword(&tokens[0], "CHECK")
}

fn matches_keyword(token: &Token, expected: &str) -> bool {
    token_text(token)
        .map(|text| text.eq_ignore_ascii_case(expected))
        .unwrap_or(false)
}

fn token_text<'a>(token: &'a Token) -> Option<&'a str> {
    match token {
        Token::Identifier(text) | Token::Keyword(text) => Some(text.as_str()),
        _ => None,
    }
}

fn extract_parenthesized_content<'a>(sql: &'a str, context: &str) -> Result<&'a str> {
    let open_paren = sql
        .find('(')
        .with_context(|| format!("{} statement missing opening parenthesis", context))?;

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

    let close_paren = close_paren
        .with_context(|| format!("{} statement missing closing parenthesis", context))?;

    Ok(&sql[open_paren + 1..close_paren])
}

struct DefinitionIterator<'a> {
    tokens: Tokenizer<'a>,
    depth: usize,
}

impl<'a> DefinitionIterator<'a> {
    fn new(input: &'a str) -> Self {
        Self {
            tokens: Tokenizer::new(input),
            depth: 0,
        }
    }
}

impl<'a> Iterator for DefinitionIterator<'a> {
    type Item = Vec<Token>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut current = Vec::new();

        while let Some(token) = self.tokens.next() {
            match token {
                Token::Comma if self.depth == 0 => {
                    if current.is_empty() {
                        continue;
                    }
                    return Some(current);
                }
                Token::ParenOpen => {
                    self.depth += 1;
                    current.push(Token::ParenOpen);
                }
                Token::ParenClose => {
                    if self.depth > 0 {
                        self.depth -= 1;
                    }
                    current.push(Token::ParenClose);
                }
                _ => current.push(token),
            }
        }

        if current.is_empty() {
            None
        } else {
            Some(current)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_defaults_with_commas() {
        let sql = r#"
            CREATE TABLE test (
                id INTEGER PRIMARY KEY,
                value TEXT DEFAULT 'a,b',
                note TEXT DEFAULT '(x,y)'
            );
        "#;

        let columns = parse_table_columns(sql).expect("parse succeeds");
        assert_eq!(columns.len(), 3);
        assert_eq!(columns[0].name, "id");
        assert!(columns[0].is_rowid_alias);
        assert_eq!(columns[1].name, "value");
        assert!(!columns[1].is_rowid_alias);
        assert_eq!(columns[2].name, "note");
    }

    #[test]
    fn parses_check_expressions() {
        let sql = r#"
            CREATE TABLE sample (
                value TEXT CHECK(value LIKE '%(test)%'),
                count INTEGER DEFAULT (1 + 2),
                CONSTRAINT positive CHECK(count > 0)
            );
        "#;

        let columns = parse_table_columns(sql).expect("parse succeeds");
        assert_eq!(columns.len(), 2);
        assert_eq!(columns[0].name, "value");
        assert_eq!(columns[1].name, "count");
    }

    #[test]
    fn parses_index_columns_with_quoted_identifiers() {
        let sql = r#"
            CREATE INDEX idx_sample ON sample ("Value,One", [Other Column], order);
        "#;

        let columns = parse_index_columns(sql).expect("parse succeeds");
        assert_eq!(
            columns,
            vec![
                "Value,One".to_string(),
                "Other Column".to_string(),
                "ORDER".to_string()
            ]
        );
    }
}
