use std::iter::Peekable;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Keyword(String),
    Identifier(String),
    QuotedIdentifier(String),
    StringLiteral(String),
    NumericLiteral(String),
    Operator(String),
    Comma,
    ParenOpen,
    ParenClose,
    Semicolon,
}

pub struct Tokenizer<'a> {
    input: &'a str,
    position: usize,
}

impl<'a> Tokenizer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self { input, position: 0 }
    }

    fn peek_char(&self) -> Option<char> {
        self.input[self.position..].chars().next()
    }

    fn peek_char_at(&self, offset: usize) -> Option<char> {
        self.input[self.position..].chars().nth(offset)
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.position += ch.len_utf8();
        Some(ch)
    }

    fn skip_whitespace_and_comments(&mut self) {
        loop {
            while matches!(self.peek_char(), Some(ch) if ch.is_whitespace()) {
                self.advance_char();
            }

            let ch = match self.peek_char() {
                Some(ch) => ch,
                None => return,
            };

            if ch == '-' && matches!(self.peek_char_at(1), Some('-')) {
                self.advance_char();
                self.advance_char();
                while let Some(next) = self.peek_char() {
                    self.advance_char();
                    if next == '\n' {
                        break;
                    }
                }
                continue;
            }

            if ch == '/' && matches!(self.peek_char_at(1), Some('*')) {
                self.advance_char();
                self.advance_char();
                while let Some(next) = self.peek_char() {
                    self.advance_char();
                    if next == '*' && matches!(self.peek_char(), Some('/')) {
                        self.advance_char();
                        break;
                    }
                }
                continue;
            }

            break;
        }
    }

    fn read_identifier(&mut self) -> Token {
        let start = self.position;
        self.advance_char();
        while matches!(self.peek_char(), Some(ch) if is_identifier_continue(ch)) {
            self.advance_char();
        }
        let text = &self.input[start..self.position];
        let upper = text.to_ascii_uppercase();
        if is_keyword(&upper) {
            Token::Keyword(upper)
        } else {
            Token::Identifier(text.to_string())
        }
    }

    fn read_number(&mut self) -> Token {
        let start = self.position;
        self.advance_char();
        while matches!(self.peek_char(), Some(ch) if ch.is_ascii_digit()) {
            self.advance_char();
        }
        let text = &self.input[start..self.position];
        Token::NumericLiteral(text.to_string())
    }

    fn read_string_literal(&mut self) -> Option<Token> {
        self.advance_char();
        let mut value = String::new();
        while let Some(ch) = self.advance_char() {
            if ch == '\'' {
                if matches!(self.peek_char(), Some('\'')) {
                    self.advance_char();
                    value.push('\'');
                    continue;
                }
                return Some(Token::StringLiteral(value));
            }
            value.push(ch);
        }
        None
    }

    fn read_quoted_identifier(&mut self, terminator: char) -> Option<Token> {
        self.advance_char();
        let mut value = String::new();
        while let Some(ch) = self.advance_char() {
            if ch == terminator {
                if matches!(self.peek_char(), Some(next) if next == terminator) {
                    self.advance_char();
                    value.push(terminator);
                    continue;
                }
                return Some(Token::QuotedIdentifier(value));
            }
            value.push(ch);
        }
        None
    }
}

impl<'a> Iterator for Tokenizer<'a> {
    type Item = Token;

    fn next(&mut self) -> Option<Self::Item> {
        self.skip_whitespace_and_comments();
        let ch = self.peek_char()?;

        if ch == '-' && matches!(self.peek_char_at(1), Some(d) if d.is_ascii_digit()) {
            let start = self.position;
            self.advance_char();
            while matches!(self.peek_char(), Some(next) if next.is_ascii_digit()) {
                self.advance_char();
            }
            let text = &self.input[start..self.position];
            return Some(Token::NumericLiteral(text.to_string()));
        }

        if ch.is_ascii_digit() {
            return Some(self.read_number());
        }

        match ch {
            '\'' => return self.read_string_literal(),
            '"' => return self.read_quoted_identifier('"'),
            '[' => return self.read_quoted_identifier(']'),
            '(' => {
                self.advance_char();
                return Some(Token::ParenOpen);
            }
            ')' => {
                self.advance_char();
                return Some(Token::ParenClose);
            }
            ',' => {
                self.advance_char();
                return Some(Token::Comma);
            }
            ';' => {
                self.advance_char();
                return Some(Token::Semicolon);
            }
            '=' | '*' | '+' | '-' | '/' | '<' | '>' => {
                self.advance_char();
                let mut text = ch.to_string();
                if let Some(next) = self.peek_char() {
                    let pair = format!("{}{}", ch, next);
                    if matches!(pair.as_str(), "!=" | "<>" | "<=" | ">=") {
                        self.advance_char();
                        text = pair;
                    }
                }
                return Some(Token::Operator(text));
            }
            _ => {}
        }

        if is_identifier_start(ch) {
            return Some(self.read_identifier());
        }

        // Unknown token, consume the character to avoid infinite loops.
        self.advance_char();
        self.next()
    }
}

fn is_identifier_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_identifier_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

fn is_keyword(text: &str) -> bool {
    matches!(
        text,
        "SELECT" | "FROM" | "WHERE" | "AND" | "OR" | "LIMIT" | "OFFSET" | "ORDER" | "BY"
    )
}

pub fn tokenize(input: &str) -> Peekable<Tokenizer<'_>> {
    Tokenizer::new(input).peekable()
}
