//! AST for the moftp script language (SPEC §2.2).

use std::fmt;

/// A parsed script: a sequence of top-level nodes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Script {
    pub nodes: Vec<Node>,
}

impl Script {
    pub fn new(nodes: Vec<Node>) -> Self {
        Self { nodes }
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

/// Command syntax tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Simple {
        argv: Vec<String>,
        bg: bool,
    },
    Group(Box<Script>),
    Seq(Vec<Node>),
    And(Box<Node>, Box<Node>),
    Or(Box<Node>, Box<Node>),
    Background(Box<Node>),
    Pipe(Vec<Node>),
    /// Output redirection (`>` / `>>`) applied to a simple command or group.
    Redirect {
        inner: Box<Node>,
        target: String,
        append: bool,
    },
}

impl Node {
    /// Render a node back into valid script text. Background jobs re-run this
    /// text through the interpreter so that aliases, expansions and control
    /// flow are applied identically to foreground commands.
    pub fn to_source(&self) -> String {
        match self {
            Node::Simple { argv, .. } => argv
                .iter()
                .map(|w| quote_word(w))
                .collect::<Vec<_>>()
                .join(" "),
            Node::Group(script) => format!("( {} )", script.to_source()),
            Node::Seq(nodes) => nodes
                .iter()
                .map(Node::to_source)
                .collect::<Vec<_>>()
                .join("; "),
            Node::And(a, b) => format!("{} && {}", a.to_source(), b.to_source()),
            Node::Or(a, b) => format!("{} || {}", a.to_source(), b.to_source()),
            Node::Background(n) => format!("{} &", n.to_source()),
            Node::Pipe(parts) => parts
                .iter()
                .map(primary_source)
                .collect::<Vec<_>>()
                .join(" | "),
            Node::Redirect {
                inner,
                target,
                append,
            } => format!(
                "{} {} {}",
                primary_source(inner),
                if *append { ">>" } else { ">" },
                quote_word(target)
            ),
        }
    }
}

/// Render a node used as an operand of `|` or `>`, parenthesizing compound
/// nodes so that re-parsing preserves precedence.
fn primary_source(node: &Node) -> String {
    match node {
        Node::Seq(_) | Node::And(_, _) | Node::Or(_, _) | Node::Background(_) => {
            format!("( {} )", node.to_source())
        }
        Node::Pipe(_) => format!("( {} )", node.to_source()),
        other => other.to_source(),
    }
}

impl Script {
    pub fn to_source(&self) -> String {
        self.nodes
            .iter()
            .map(Node::to_source)
            .collect::<Vec<_>>()
            .join("; ")
    }
}

/// Quote a single word so that re-parsing yields the original string.
pub fn quote_word(word: &str) -> String {
    if word.is_empty() {
        return "''".into();
    }
    const SPECIAL: &[char] = &[
        ' ', '\t', '\r', '\n', ';', '&', '|', '(', ')', '<', '>', '#', '\'', '"', '\\',
    ];
    if !word.chars().any(|c| SPECIAL.contains(&c)) {
        return word.to_string();
    }
    // Single-quote everything except embedded single quotes, which are written
    // as escaped characters outside the quotes.
    let mut out = String::new();
    let mut chunk = String::new();
    for c in word.chars() {
        if c == '\'' {
            if !chunk.is_empty() {
                out.push('\'');
                out.push_str(&chunk);
                out.push('\'');
                chunk.clear();
            }
            out.push_str("\\'");
        } else {
            chunk.push(c);
        }
    }
    if !chunk.is_empty() {
        out.push('\'');
        out.push_str(&chunk);
        out.push('\'');
    }
    out
}

impl fmt::Display for Script {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_source())
    }
}

impl fmt::Display for Node {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_source())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_word_roundtrip() {
        for s in [
            "",
            "plain",
            "hello world",
            "a;b",
            "it's",
            "'quoted'",
            "a#b",
            "back\\slash",
            "中文 空格",
        ] {
            let quoted = quote_word(s);
            let script = crate::lang::parser::parse(&quoted).unwrap();
            assert_eq!(script.nodes.len(), 1);
            let Node::Simple { argv, .. } = &script.nodes[0] else {
                panic!("expected simple command for {quoted}");
            };
            assert_eq!(argv, &vec![s.to_string()], "quoted={quoted}");
        }
    }

    #[test]
    fn redirect_and_pipe_roundtrip() {
        for src in [
            "echo hi > out.txt",
            "echo hi >> 'file name.txt'",
            "echo a | grep b > out.txt",
            "( ls; cls ) > out.txt",
            "echo hi > out.txt &; echo next",
            "echo a && echo b > f || echo c",
        ] {
            let ast = crate::lang::parser::parse(src).unwrap();
            assert_eq!(
                crate::lang::parser::parse(&ast.to_source()).unwrap(),
                ast,
                "src={src}"
            );
        }
    }

    #[test]
    fn display_nodes() {
        let n = Node::And(
            Box::new(Node::Simple {
                argv: vec!["echo".into(), "a b".into()],
                bg: false,
            }),
            Box::new(Node::Simple {
                argv: vec!["echo".into(), "ok".into()],
                bg: false,
            }),
        );
        assert_eq!(n.to_source(), "echo 'a b' && echo ok");
    }
}
