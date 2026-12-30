//! Lexer for the moftp script language (SPEC §2.1).
//!
//! Produces tokens with 1-based line/column positions so parse errors can
//! report exact locations. Supported constructs: `;`, `&&`, `||`, `&`, `|`,
//! `(`, `)`, `<`, `>`, `>>`, `'...'`, `"..."`, `\`, newlines and `#` comments.

use std::fmt;

use moftp_core::error::Error;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TokenKind {
    Word(String),
    Semi,
    AndIf,
    OrIf,
    Amp,
    Pipe,
    LParen,
    RParen,
    /// `<` or `>` (single-character redirection / unsupported input redirect).
    Redirect(char),
    /// `>>` (append output redirection).
    Append,
    Newline,
    Eof,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub line: usize,
    pub col: usize,
}

impl Token {
    pub fn describe(&self) -> String {
        match &self.kind {
            TokenKind::Word(w) => format!("word '{w}'"),
            TokenKind::Semi => "';'".into(),
            TokenKind::AndIf => "'&&'".into(),
            TokenKind::OrIf => "'||'".into(),
            TokenKind::Amp => "'&'".into(),
            TokenKind::Pipe => "'|'".into(),
            TokenKind::LParen => "'('".into(),
            TokenKind::RParen => "')'".into(),
            TokenKind::Redirect(c) => format!("'{c}'"),
            TokenKind::Append => "'>>'".into(),
            TokenKind::Newline => "newline".into(),
            TokenKind::Eof => "end of script".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    pub message: String,
    pub line: usize,
    pub col: usize,
}

impl ParseError {
    pub fn new(message: impl Into<String>, line: usize, col: usize) -> Self {
        Self {
            message: message.into(),
            line,
            col,
        }
    }

    /// Script parse errors always map to exit code 2 (SPEC §3).
    pub fn code(&self) -> i32 {
        2
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "line {}, column {}: {}",
            self.line, self.col, self.message
        )
    }
}

impl std::error::Error for ParseError {}

impl From<ParseError> for Error {
    fn from(e: ParseError) -> Self {
        Error::Command(e.to_string())
    }
}

struct Lexer {
    chars: Vec<char>,
    pos: usize,
    line: usize,
    col: usize,
}

impl Lexer {
    fn new(input: &str) -> Self {
        Self {
            chars: input.chars().collect(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn peek(&self) -> Option<char> {
        self.chars.get(self.pos).copied()
    }

    fn bump(&mut self) -> Option<char> {
        let c = self.chars.get(self.pos).copied()?;
        self.pos += 1;
        if c == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(c)
    }

    fn skip_blanks(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\r')) {
            self.bump();
        }
    }

    fn tokenize(&mut self) -> Result<Vec<Token>, ParseError> {
        let mut tokens = Vec::new();
        loop {
            self.skip_blanks();
            let Some(c) = self.peek() else {
                break;
            };
            let (line, col) = (self.line, self.col);
            match c {
                '#' => {
                    // Comment only at the start of a word (line start or after whitespace).
                    while let Some(ch) = self.peek() {
                        if ch == '\n' {
                            break;
                        }
                        self.bump();
                    }
                }
                '\n' => {
                    self.bump();
                    tokens.push(Token {
                        kind: TokenKind::Newline,
                        line,
                        col,
                    });
                }
                ';' => {
                    self.bump();
                    tokens.push(Token {
                        kind: TokenKind::Semi,
                        line,
                        col,
                    });
                }
                '&' => {
                    self.bump();
                    let kind = if self.peek() == Some('&') {
                        self.bump();
                        TokenKind::AndIf
                    } else {
                        TokenKind::Amp
                    };
                    tokens.push(Token { kind, line, col });
                }
                '|' => {
                    self.bump();
                    let kind = if self.peek() == Some('|') {
                        self.bump();
                        TokenKind::OrIf
                    } else {
                        TokenKind::Pipe
                    };
                    tokens.push(Token { kind, line, col });
                }
                '(' => {
                    self.bump();
                    tokens.push(Token {
                        kind: TokenKind::LParen,
                        line,
                        col,
                    });
                }
                ')' => {
                    self.bump();
                    tokens.push(Token {
                        kind: TokenKind::RParen,
                        line,
                        col,
                    });
                }
                '>' => {
                    self.bump();
                    let kind = if self.peek() == Some('>') {
                        self.bump();
                        TokenKind::Append
                    } else {
                        TokenKind::Redirect('>')
                    };
                    tokens.push(Token { kind, line, col });
                }
                '<' => {
                    self.bump();
                    tokens.push(Token {
                        kind: TokenKind::Redirect('<'),
                        line,
                        col,
                    });
                }
                _ => {
                    let word = self.read_word()?;
                    tokens.push(Token {
                        kind: TokenKind::Word(word),
                        line,
                        col,
                    });
                }
            }
        }
        tokens.push(Token {
            kind: TokenKind::Eof,
            line: self.line,
            col: self.col,
        });
        Ok(tokens)
    }

    /// Read one word composed of unquoted characters, quoted sections and escapes.
    fn read_word(&mut self) -> Result<String, ParseError> {
        let mut word = String::new();
        while let Some(c) = self.peek() {
            match c {
                ' ' | '\t' | '\r' | '\n' | ';' | '&' | '|' | '(' | ')' | '<' | '>' => break,
                '#' if word.is_empty() => break,
                '\\' => {
                    let (line, col) = (self.line, self.col);
                    self.bump();
                    match self.peek() {
                        Some('\n') => {
                            // Line continuation: consume the newline and keep reading the word.
                            self.bump();
                        }
                        Some(next) => {
                            self.bump();
                            word.push(next);
                        }
                        None => {
                            return Err(ParseError::new("trailing backslash", line, col));
                        }
                    }
                }
                '\'' => {
                    let (line, col) = (self.line, self.col);
                    self.bump();
                    let mut closed = false;
                    while let Some(ch) = self.bump() {
                        if ch == '\'' {
                            closed = true;
                            break;
                        }
                        word.push(ch);
                    }
                    if !closed {
                        return Err(ParseError::new("unterminated single quote", line, col));
                    }
                }
                '"' => {
                    let (line, col) = (self.line, self.col);
                    self.bump();
                    let mut closed = false;
                    while let Some(ch) = self.bump() {
                        if ch == '"' {
                            closed = true;
                            break;
                        }
                        if ch == '\\' {
                            let (bline, bcol) = (self.line, self.col);
                            match self.peek() {
                                Some(next @ ('"' | '\\' | '$' | '\n')) => {
                                    self.bump();
                                    word.push(next);
                                }
                                Some(next) => {
                                    self.bump();
                                    word.push('\\');
                                    word.push(next);
                                }
                                None => {
                                    return Err(ParseError::new(
                                        "trailing backslash in double quote",
                                        bline,
                                        bcol,
                                    ));
                                }
                            }
                        } else {
                            word.push(ch);
                        }
                    }
                    if !closed {
                        return Err(ParseError::new("unterminated double quote", line, col));
                    }
                }
                _ => {
                    self.bump();
                    word.push(c);
                }
            }
        }
        Ok(word)
    }
}

/// Tokenize `input` into a token stream terminated by [`TokenKind::Eof`].
pub fn tokenize(input: &str) -> Result<Vec<Token>, ParseError> {
    Lexer::new(input).tokenize()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn words(input: &str) -> Vec<String> {
        tokenize(input)
            .unwrap()
            .into_iter()
            .filter_map(|t| match t.kind {
                TokenKind::Word(w) => Some(w),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn simple_words() {
        assert_eq!(words("echo hello world"), ["echo", "hello", "world"]);
    }

    #[test]
    fn tabs_and_crlf() {
        assert_eq!(words("echo\thello\r\n"), ["echo", "hello"]);
    }

    #[test]
    fn single_quotes() {
        assert_eq!(
            words("echo 'hello world' 'a;b&c'"),
            ["echo", "hello world", "a;b&c"]
        );
    }

    #[test]
    fn double_quotes_and_escapes() {
        assert_eq!(
            words(r#"echo "a \"b\" \\ \$c" "a \q""#),
            ["echo", "a \"b\" \\ $c", "a \\q"]
        );
    }

    #[test]
    fn escaped_word_chars() {
        assert_eq!(
            words(r"echo foo\ bar a\;b c\&d"),
            ["echo", "foo bar", "a;b", "c&d"]
        );
    }

    #[test]
    fn line_continuation_outside_quotes() {
        let toks = tokenize("echo hel\\\nlo").unwrap();
        assert_eq!(words("echo hel\\\nlo"), ["echo", "hello"]);
        assert_eq!(
            toks.iter().filter(|t| t.kind == TokenKind::Newline).count(),
            0
        );
    }

    #[test]
    fn newline_in_double_quotes_via_escape() {
        assert_eq!(words("echo \"a\\\nb\""), ["echo", "a\nb"]);
    }

    #[test]
    fn operators() {
        let toks = tokenize("a;b && c || d & e | (f)").unwrap();
        let kinds: Vec<_> = toks.into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Word("a".into()),
                TokenKind::Semi,
                TokenKind::Word("b".into()),
                TokenKind::AndIf,
                TokenKind::Word("c".into()),
                TokenKind::OrIf,
                TokenKind::Word("d".into()),
                TokenKind::Amp,
                TokenKind::Word("e".into()),
                TokenKind::Pipe,
                TokenKind::LParen,
                TokenKind::Word("f".into()),
                TokenKind::RParen,
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn comments() {
        assert_eq!(
            words("echo a # comment ; not run\necho b"),
            ["echo", "a", "echo", "b"]
        );
        assert_eq!(words("# whole line\necho a#b"), ["echo", "a#b"]);
    }

    #[test]
    fn line_column_positions() {
        let toks = tokenize("echo a\n  && bad").unwrap();
        let and = toks.iter().find(|t| t.kind == TokenKind::AndIf).unwrap();
        assert_eq!((and.line, and.col), (2, 3));
        let bad = toks
            .iter()
            .find(|t| t.kind == TokenKind::Word("bad".into()))
            .unwrap();
        assert_eq!((bad.line, bad.col), (2, 6));
    }

    #[test]
    fn unterminated_single_quote_position() {
        let err = tokenize("echo ok\nfoo 'bar").unwrap_err();
        assert_eq!(err.line, 2);
        assert_eq!(err.col, 5);
        assert!(err.message.contains("single quote"));
    }

    #[test]
    fn unterminated_double_quote_position() {
        let err = tokenize("echo \"unclosed").unwrap_err();
        assert_eq!((err.line, err.col), (1, 6));
    }

    #[test]
    fn trailing_backslash_error() {
        let err = tokenize("echo abc\\").unwrap_err();
        assert_eq!((err.line, err.col), (1, 9));
        assert!(err.message.contains("trailing backslash"));
    }

    #[test]
    fn unicode_words() {
        assert_eq!(words("echo 中文 空格"), ["echo", "中文", "空格"]);
    }

    #[test]
    fn redirect_tokens() {
        let toks = tokenize("echo hi > out < in").unwrap();
        assert_eq!(
            toks.iter()
                .filter(|t| matches!(t.kind, TokenKind::Redirect(_)))
                .count(),
            2
        );
    }

    #[test]
    fn append_and_pipe_vs_or_tokens() {
        let toks = tokenize("a >> b | c || d && e > f").unwrap();
        let kinds: Vec<_> = toks.into_iter().map(|t| t.kind).collect();
        assert_eq!(
            kinds,
            vec![
                TokenKind::Word("a".into()),
                TokenKind::Append,
                TokenKind::Word("b".into()),
                TokenKind::Pipe,
                TokenKind::Word("c".into()),
                TokenKind::OrIf,
                TokenKind::Word("d".into()),
                TokenKind::AndIf,
                TokenKind::Word("e".into()),
                TokenKind::Redirect('>'),
                TokenKind::Word("f".into()),
                TokenKind::Eof,
            ]
        );
    }

    #[test]
    fn operators_inside_quotes_are_words() {
        assert_eq!(
            words(r#"echo '>' '>>' '|' "a > b | c""#),
            ["echo", ">", ">>", "|", "a > b | c"]
        );
    }
}
