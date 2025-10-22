use crate::records::Literal;
use crate::schema::normalize_identifier;

#[derive(Debug)]
pub struct SelectQuery {
    pub columns: Vec<String>,
    pub table: String,
    pub filter: Option<Filter>,
}

// represent a simple equality filter column = literal
#[derive(Debug, Clone)]
pub struct Filter {
    pub column: String,
    pub value: Literal,
}

// very small ad-hoc parser that recognizes select count(*) from table
pub fn parse_count_query(query: &str) -> Option<String> {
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
pub fn parse_select_query(query: &str) -> Option<SelectQuery> {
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
    let column_tokens = &parts[1..from_index];
    // glue tokens between select and from back into the original comma-separated list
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
