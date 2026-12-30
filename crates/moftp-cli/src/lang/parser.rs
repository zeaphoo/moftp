//! Recursive-descent parser for the moftp script language (SPEC §2.1/§2.2).
//!
//! EBNF:
//! ```ebnf
//! script      := (line | newline)* ;
//! line        := pipeline ( (';' | '&&' | '||' | '&') pipeline )* [ '&' ] ;
//! pipeline    := redirectable ( '|' redirectable )* ;
//! redirectable := ( group | simple_cmd ) ( ('>' | '>>') word )? ;
//! group       := '(' script ')' | simple_cmd ;
//! simple_cmd  := word ( whitespace word )* ;
//! ```

use crate::lang::ast::{Node, Script};
use crate::lang::lexer::{tokenize, ParseError, Token, TokenKind};

pub struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    pub fn new(input: &str) -> Result<Self, ParseError> {
        Ok(Self {
            tokens: tokenize(input)?,
            pos: 0,
        })
    }

    fn peek(&self) -> &Token {
        &self.tokens[self.pos.min(self.tokens.len() - 1)]
    }

    fn next(&mut self) -> &Token {
        let idx = self.pos.min(self.tokens.len() - 1);
        self.pos = (self.pos + 1).min(self.tokens.len() - 1);
        &self.tokens[idx]
    }

    fn unexpected(&self, expected: &str) -> ParseError {
        let t = self.peek();
        ParseError::new(
            format!("expected {expected}, found {}", t.describe()),
            t.line,
            t.col,
        )
    }

    /// Parse the whole input as a script.
    pub fn parse(&mut self) -> Result<Script, ParseError> {
        self.parse_script(false)
    }

    fn parse_script(&mut self, in_group: bool) -> Result<Script, ParseError> {
        let mut nodes = Vec::new();
        loop {
            while self.peek().kind == TokenKind::Newline {
                self.next();
            }
            match self.peek().kind {
                TokenKind::Eof => break,
                TokenKind::RParen if in_group => break,
                _ => {}
            }
            let line_nodes = self.parse_line()?;
            nodes.extend(line_nodes);
        }
        Ok(Script::new(nodes))
    }

    /// Parse one line into one or more nodes (a line may start a `Seq`).
    fn parse_line(&mut self) -> Result<Vec<Node>, ParseError> {
        let mut out = Vec::new();
        let mut node = self.parse_pipeline()?;
        loop {
            match self.peek().kind {
                TokenKind::Semi | TokenKind::Newline | TokenKind::Amp => {
                    let bg = self.peek().kind == TokenKind::Amp;
                    self.next();
                    out.push(if bg {
                        Node::Background(Box::new(mark_bg(node)))
                    } else {
                        node
                    });
                    // Consume trailing separators before the next command.
                    while matches!(self.peek().kind, TokenKind::Newline | TokenKind::Semi) {
                        self.next();
                    }
                    match self.peek().kind {
                        TokenKind::Eof | TokenKind::RParen => break,
                        _ => node = self.parse_pipeline()?,
                    }
                }
                TokenKind::AndIf => {
                    self.next();
                    let rhs = self.parse_pipeline()?;
                    node = Node::And(Box::new(node), Box::new(rhs));
                }
                TokenKind::OrIf => {
                    self.next();
                    let rhs = self.parse_pipeline()?;
                    node = Node::Or(Box::new(node), Box::new(rhs));
                }
                TokenKind::Eof | TokenKind::RParen => {
                    out.push(node);
                    return Ok(out);
                }
                _ => return Err(self.unexpected("';', '&&', '||', '&' or end of line")),
            }
        }
        Ok(out)
    }

    fn parse_pipeline(&mut self) -> Result<Node, ParseError> {
        let mut parts = vec![self.parse_redirectable()?];
        while self.peek().kind == TokenKind::Pipe {
            self.next();
            parts.push(self.parse_redirectable()?);
        }
        if parts.len() == 1 {
            Ok(parts.pop().unwrap_or_else(|| Node::Seq(Vec::new())))
        } else {
            Ok(Node::Pipe(parts))
        }
    }

    /// Parse one pipeline element: a simple command or `( ... )` group,
    /// optionally followed by `>` / `>>` and its target word.
    fn parse_redirectable(&mut self) -> Result<Node, ParseError> {
        let mut node = self.parse_primary()?;
        match self.peek().kind {
            TokenKind::Redirect('<') => {
                let t = self.peek();
                return Err(ParseError::new(
                    "input redirection '<' is not supported",
                    t.line,
                    t.col,
                ));
            }
            TokenKind::Redirect('>') | TokenKind::Append => {
                let append = self.peek().kind == TokenKind::Append;
                self.next();
                let target = match &self.peek().kind {
                    TokenKind::Word(w) => w.clone(),
                    _ => return Err(self.unexpected("a redirection target")),
                };
                self.next();
                node = Node::Redirect {
                    inner: Box::new(node),
                    target,
                    append,
                };
            }
            _ => {}
        }
        Ok(node)
    }

    fn parse_primary(&mut self) -> Result<Node, ParseError> {
        match self.peek().kind {
            TokenKind::LParen => {
                let (line, col) = (self.peek().line, self.peek().col);
                self.next();
                let script = self.parse_script(true)?;
                if script.is_empty() {
                    return Err(ParseError::new("empty group '()'", line, col));
                }
                if self.peek().kind != TokenKind::RParen {
                    return Err(self.unexpected("')'"));
                }
                self.next();
                Ok(Node::Group(Box::new(script)))
            }
            TokenKind::Word(_) => {
                let mut argv = Vec::new();
                while let TokenKind::Word(w) = &self.peek().kind {
                    argv.push(w.clone());
                    self.next();
                }
                Ok(Node::Simple { argv, bg: false })
            }
            _ => Err(self.unexpected("a command")),
        }
    }
}

fn mark_bg(node: Node) -> Node {
    match node {
        Node::Simple { argv, .. } => Node::Simple { argv, bg: true },
        other => other,
    }
}

/// Parse `input` into an AST, returning a located [`ParseError`] on invalid syntax.
pub fn parse(input: &str) -> Result<Script, ParseError> {
    Parser::new(input)?.parse()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lang::ast::Script as AstScript;

    fn simple(argv: &[&str]) -> Node {
        Node::Simple {
            argv: argv.iter().map(|s| (*s).to_string()).collect(),
            bg: false,
        }
    }

    #[test]
    fn empty_script() {
        assert_eq!(parse("").unwrap(), AstScript::new(vec![]));
        assert_eq!(parse("  \n # comment \n").unwrap(), AstScript::new(vec![]));
    }

    #[test]
    fn single_simple_command() {
        assert_eq!(
            parse("echo hello world").unwrap(),
            AstScript::new(vec![simple(&["echo", "hello", "world"])])
        );
    }

    #[test]
    fn sequence_semicolon() {
        assert_eq!(
            parse("echo a; echo b;").unwrap(),
            AstScript::new(vec![simple(&["echo", "a"]), simple(&["echo", "b"])])
        );
    }

    #[test]
    fn sequence_newlines() {
        assert_eq!(
            parse("echo a\necho b\n\necho c").unwrap(),
            AstScript::new(vec![
                simple(&["echo", "a"]),
                simple(&["echo", "b"]),
                simple(&["echo", "c"]),
            ])
        );
    }

    #[test]
    fn and_short_circuit_ast() {
        assert_eq!(
            parse("a && b").unwrap(),
            AstScript::new(vec![Node::And(
                Box::new(simple(&["a"])),
                Box::new(simple(&["b"]))
            )])
        );
    }

    #[test]
    fn or_short_circuit_ast() {
        assert_eq!(
            parse("a || b").unwrap(),
            AstScript::new(vec![Node::Or(
                Box::new(simple(&["a"])),
                Box::new(simple(&["b"]))
            )])
        );
    }

    #[test]
    fn and_or_left_associativity() {
        let ast = parse("a && b || c").unwrap();
        assert_eq!(
            ast.nodes[0],
            Node::Or(
                Box::new(Node::And(
                    Box::new(simple(&["a"])),
                    Box::new(simple(&["b"]))
                )),
                Box::new(simple(&["c"])),
            )
        );
    }

    #[test]
    fn background_simple() {
        assert_eq!(
            parse("echo hi &").unwrap(),
            AstScript::new(vec![Node::Background(Box::new(Node::Simple {
                argv: vec!["echo".into(), "hi".into()],
                bg: true,
            }))])
        );
    }

    #[test]
    fn background_group() {
        assert_eq!(
            parse("(echo a; echo b) &").unwrap(),
            AstScript::new(vec![Node::Background(Box::new(Node::Group(Box::new(
                AstScript::new(vec![simple(&["echo", "a"]), simple(&["echo", "b"])])
            ))))])
        );
    }

    #[test]
    fn background_compound() {
        let ast = parse("a && b &").unwrap();
        assert!(matches!(ast.nodes[0], Node::Background(_)));
        assert!(matches!(
            &ast.nodes[0],
            Node::Background(inner) if matches!(**inner, Node::And(_, _))
        ));
    }

    #[test]
    fn nested_groups() {
        let ast = parse("(echo a; (echo b) && echo c)").unwrap();
        assert_eq!(ast.nodes.len(), 1);
        let Node::Group(inner) = &ast.nodes[0] else {
            panic!("expected group");
        };
        assert_eq!(inner.nodes.len(), 2);
        assert!(matches!(inner.nodes[1], Node::And(_, _)));
    }

    #[test]
    fn pipe_ast() {
        let ast = parse("echo a | cat").unwrap();
        assert!(matches!(&ast.nodes[0], Node::Pipe(parts) if parts.len() == 2));
    }

    #[test]
    fn multi_stage_pipe_and_group_operand() {
        let ast = parse("(echo a; echo b) | grep a | wc -l").unwrap();
        let Node::Pipe(parts) = &ast.nodes[0] else {
            panic!("expected pipe");
        };
        assert_eq!(parts.len(), 3);
        assert!(matches!(parts[0], Node::Group(_)));
    }

    #[test]
    fn redirection_ast() {
        assert_eq!(
            parse("echo hi > out.txt").unwrap(),
            AstScript::new(vec![Node::Redirect {
                inner: Box::new(simple(&["echo", "hi"])),
                target: "out.txt".into(),
                append: false,
            }])
        );
        assert_eq!(
            parse("echo hi >> 'a b.txt'").unwrap(),
            AstScript::new(vec![Node::Redirect {
                inner: Box::new(simple(&["echo", "hi"])),
                target: "a b.txt".into(),
                append: true,
            }])
        );
    }

    #[test]
    fn redirection_on_group_and_in_pipe() {
        let ast = parse("(echo a; cls) > out.txt | grep a").unwrap();
        let Node::Pipe(parts) = &ast.nodes[0] else {
            panic!("expected pipe");
        };
        assert!(matches!(
            &parts[0],
            Node::Redirect { inner, append: false, .. } if matches!(**inner, Node::Group(_))
        ));
    }

    #[test]
    fn quoted_and_escaped_words() {
        assert_eq!(
            parse(r#"echo 'a b' "c;d" e\ f"#).unwrap(),
            AstScript::new(vec![simple(&["echo", "a b", "c;d", "e f"])])
        );
    }

    #[test]
    fn comment_and_continuation() {
        assert_eq!(
            parse("echo a # ignore ; this\necho b\\\nc").unwrap(),
            AstScript::new(vec![simple(&["echo", "a"]), simple(&["echo", "bc"])])
        );
    }

    #[test]
    fn unclosed_group_error_location() {
        let err = parse("echo a\n(echo b").unwrap_err();
        assert_eq!((err.line, err.col), (2, 8));
        assert!(err.message.contains("')'"));
    }

    #[test]
    fn unexpected_rparen_error_location() {
        let err = parse("echo a\n  )").unwrap_err();
        assert_eq!((err.line, err.col), (2, 3));
    }

    #[test]
    fn leading_operator_error() {
        let err = parse("  && echo a").unwrap_err();
        assert_eq!((err.line, err.col), (1, 3));
        assert!(err.message.contains("a command"));
    }

    #[test]
    fn empty_group_error() {
        let err = parse("echo a; ()").unwrap_err();
        assert_eq!((err.line, err.col), (1, 9));
        assert!(err.message.contains("empty group"));
    }

    #[test]
    fn unterminated_redirection_error() {
        let err = parse("echo hi >").unwrap_err();
        assert_eq!((err.line, err.col), (1, 10));
        assert!(err.message.contains("redirection target"));

        let err = parse("echo hi >> ; echo next").unwrap_err();
        assert_eq!((err.line, err.col), (1, 12));
        assert!(err.message.contains("redirection target"));

        let err = parse("echo hi | > out.txt").unwrap_err();
        assert_eq!((err.line, err.col), (1, 11));
        assert!(err.message.contains("a command"));
    }

    #[test]
    fn pipe_and_or_disambiguation() {
        let ast = parse("echo a || echo b").unwrap();
        assert!(matches!(ast.nodes[0], Node::Or(_, _)));
        let ast = parse("echo a && echo b > out").unwrap();
        assert!(matches!(ast.nodes[0], Node::And(_, _)));
        let err = parse("echo a | | echo b").unwrap_err();
        assert!(err.message.contains("a command"));
    }

    #[test]
    fn stray_ampersand_error() {
        let err = parse("echo a & & echo b").unwrap_err();
        assert!(err.message.contains("a command"));
        assert_eq!(err.line, 1);
    }

    #[test]
    fn unicode_and_quotes_roundtrip() {
        let ast = parse("echo '中文 空格' 'a;b'").unwrap();
        let src = ast.to_source();
        assert_eq!(parse(&src).unwrap(), ast);
    }
}
