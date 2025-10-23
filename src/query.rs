use std::iter::Peekable;

use crate::records::Literal;
use crate::schema::normalize_identifier;
use crate::sql::tokenizer::{Token, Tokenizer};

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
    let mut tokens = Tokenizer::new(query).peekable();

    match tokens.next()? {
        Token::Keyword(keyword) if keyword == "SELECT" => {}
        _ => return None,
    }

    let columns = parse_column_list(&mut tokens)?;

    match tokens.next()? {
        Token::Keyword(keyword) if keyword == "FROM" => {}
        _ => return None,
    }

    let table_token = tokens.next()?;
    let table = match table_token {
        Token::Identifier(text) | Token::QuotedIdentifier(text) => normalize_identifier(&text),
        _ => return None,
    };
    if table.is_empty() {
        return None;
    }

    let mut filter = None;

    match tokens.peek() {
        None => {}
        Some(Token::Semicolon) => {
            consume_semicolons(&mut tokens);
            if tokens.peek().is_some() {
                return None;
            }
        }
        Some(Token::Keyword(keyword)) if keyword == "WHERE" => {
            tokens.next();
            filter = Some(parse_where_clause(&mut tokens)?);
            consume_semicolons(&mut tokens);
            if tokens.peek().is_some() {
                return None;
            }
        }
        _ => return None,
    }

    Some(SelectQuery {
        columns,
        table,
        filter,
    })
}

fn consume_semicolons<I>(tokens: &mut Peekable<I>)
where
    I: Iterator<Item = Token>,
{
    while let Some(Token::Semicolon) = tokens.peek() {
        tokens.next();
    }
}

fn parse_column_list<I>(tokens: &mut Peekable<I>) -> Option<Vec<String>>
where
    I: Iterator<Item = Token>,
{
    let mut columns = Vec::new();
    let mut expect_column = true;

    while let Some(peeked) = tokens.peek() {
        match peeked {
            Token::Keyword(keyword) if keyword == "FROM" => break,
            Token::Comma => {
                if expect_column {
                    return None;
                }
                tokens.next();
                expect_column = true;
            }
            Token::Identifier(_) | Token::QuotedIdentifier(_) | Token::Operator(_) => {
                let token = tokens.next()?;
                let name = match token {
                    Token::Identifier(text) | Token::QuotedIdentifier(text) => {
                        normalize_identifier(&text)
                    }
                    Token::Operator(op) if op == "*" => normalize_identifier(&op),
                    _ => return None,
                };
                if name.is_empty() {
                    return None;
                }
                columns.push(name);
                expect_column = false;
            }
            Token::Semicolon => return None,
            _ => return None,
        }
    }

    if columns.is_empty() || expect_column {
        return None;
    }

    Some(columns)
}

// parse a trivial where clause of the form column = literal
fn parse_where_clause<I>(tokens: &mut Peekable<I>) -> Option<Filter>
where
    I: Iterator<Item = Token>,
{
    let column_token = tokens.next()?;
    let column = match column_token {
        Token::Identifier(text) | Token::QuotedIdentifier(text) => normalize_identifier(&text),
        _ => return None,
    };
    if column.is_empty() {
        return None;
    }

    match tokens.next()? {
        Token::Operator(op) if op == "=" => {}
        _ => return None,
    };

    let value_token = tokens.next()?;
    let value = parse_literal(value_token)?;

    if let Some(next) = tokens.peek() {
        if !matches!(next, Token::Semicolon) {
            return None;
        }
    }

    Some(Filter { column, value })
}

// convert a literal token into a strongly typed literal
fn parse_literal(token: Token) -> Option<Literal> {
    match token {
        Token::StringLiteral(text) => Some(Literal::Text(text)),
        Token::NumericLiteral(text) => text.parse::<i64>().ok().map(Literal::Integer),
        Token::QuotedIdentifier(text) => Some(Literal::Text(text)),
        Token::Identifier(text) => Some(Literal::Text(text)),
        Token::Keyword(text) => Some(Literal::Text(text)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_select_with_quoted_identifier() {
        let query = r#"SELECT "Full Name" FROM People;"#;
        let parsed = parse_select_query(query).expect("failed to parse select query");
        assert_eq!(parsed.columns, vec!["Full Name".to_string()]);
        assert_eq!(parsed.table, "People");
        assert!(parsed.filter.is_none());
    }

    #[test]
    fn parse_select_with_string_literal() {
        let query = "SELECT name FROM users WHERE description = 'Hello, world!';";
        let parsed = parse_select_query(query).expect("failed to parse select query");
        let filter = parsed.filter.expect("missing filter");
        assert_eq!(filter.column, "description");
        match filter.value {
            Literal::Text(text) => assert_eq!(text, "Hello, world!"),
            _ => panic!("expected text literal"),
        }
    }

    #[test]
    fn parse_select_with_mixed_case_keywords() {
        let query = "SeLeCt id FrOm users WhErE id = 42";
        let parsed = parse_select_query(query).expect("failed to parse select query");
        assert_eq!(parsed.columns, vec!["id".to_string()]);
        assert_eq!(parsed.table, "users");
        let filter = parsed.filter.expect("missing filter");
        assert_eq!(filter.column, "id");
        match filter.value {
            Literal::Integer(value) => assert_eq!(value, 42),
            _ => panic!("expected integer literal"),
        }
    }
}
