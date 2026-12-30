use globset::{GlobBuilder, GlobMatcher};

/// Join a remote (POSIX-style) base directory with a relative or absolute path.
/// `..` and `.` are resolved lexically. A leading `~` is kept for backend expansion.
pub fn join_remote(base: &str, path: &str) -> String {
    let path = path.trim();
    if path.is_empty() {
        return normalize_remote(base);
    }
    let combined =
        if path.starts_with('/') || path.starts_with('~') || base.is_empty() || base == "." {
            path.to_string()
        } else {
            format!("{}/{}", base.trim_end_matches('/'), path)
        };
    normalize_remote(&combined)
}

pub fn normalize_remote(path: &str) -> String {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if let Some(last) = parts.last() {
                    if *last != ".." {
                        parts.pop();
                    } else if !absolute {
                        parts.push("..");
                    }
                } else if !absolute {
                    parts.push("..");
                }
            }
            other => parts.push(other),
        }
    }
    let joined = parts.join("/");
    if absolute {
        format!("/{joined}")
    } else if joined.is_empty() {
        ".".into()
    } else {
        joined
    }
}

pub fn dirname(path: &str) -> String {
    let p = path.trim_end_matches('/');
    if p.is_empty() {
        return if path.starts_with('/') {
            "/".into()
        } else {
            ".".into()
        };
    }
    match p.rfind('/') {
        None => ".".into(),
        Some(0) => "/".into(),
        Some(i) => p[..i].to_string(),
    }
}

pub fn basename(path: &str) -> String {
    let p = path.trim_end_matches('/');
    match p.rfind('/') {
        Some(i) => p[i + 1..].to_string(),
        None => p.to_string(),
    }
}

/// Split a path into its directory part and final component.
pub fn split_path(path: &str) -> (String, String) {
    (dirname(path), basename(path))
}

/// Return true if `path` matches `glob`. Supports `*`, `?`, `[...]`, `**`.
/// Single-component patterns also match nested paths (lftp `mget` semantics).
pub fn glob_match(glob: &str, path: &str) -> bool {
    glob_match_case(glob, path, true)
}

/// Case-controlled variant of [`glob_match`].
pub fn glob_match_case(glob: &str, path: &str, case_sensitive: bool) -> bool {
    match glob_to_matcher_case(glob, case_sensitive) {
        Ok(m) => m.is_match(path),
        Err(_) => glob == path,
    }
}

pub fn glob_to_matcher(glob: &str) -> Result<GlobMatcher, globset::Error> {
    glob_to_matcher_case(glob, true)
}

pub fn glob_to_matcher_case(
    glob: &str,
    case_sensitive: bool,
) -> Result<GlobMatcher, globset::Error> {
    let mut pattern = glob.to_string();
    // Single-component glob like `*.txt` should also match nested paths, like lftp mget.
    if !pattern.contains('/') && !pattern.starts_with("**/") {
        pattern = format!("**/{pattern}");
    }
    Ok(GlobBuilder::new(&pattern)
        .literal_separator(true)
        .case_insensitive(!case_sensitive)
        .build()?
        .compile_matcher())
}

/// True if the string contains glob metacharacters.
pub fn has_glob(s: &str) -> bool {
    s.contains('*') || s.contains('?') || s.contains('[')
}

/// Expand `~` and `~user` at the start of a local path.
pub fn expand_tilde(path: &str) -> std::path::PathBuf {
    let home = std::env::var_os("HOME")
        .map(std::path::PathBuf::from)
        .unwrap_or_default();
    if path == "~" {
        return home;
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return home.join(rest);
    }
    std::path::PathBuf::from(path)
}

/// Shell-like word splitting following SPEC.md §2.1: single/double quotes,
/// backslash escapes, and `#` comments at the start of a word.
pub fn split_words(line: &str) -> Result<Vec<String>, String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = line.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            ' ' | '\t' | '\r' | '\n' => {
                if in_word {
                    words.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            '#' if !in_word => {
                for c in chars.by_ref() {
                    if c == '\n' {
                        break;
                    }
                }
            }
            '\'' => {
                in_word = true;
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '\'' {
                        closed = true;
                        break;
                    }
                    cur.push(c);
                }
                if !closed {
                    return Err("unterminated single quote".into());
                }
            }
            '"' => {
                in_word = true;
                let mut closed = false;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        closed = true;
                        break;
                    }
                    if c == '\\' {
                        match chars.peek().copied() {
                            Some(next @ ('"' | '\\' | '$' | '\n')) => {
                                chars.next();
                                cur.push(next);
                            }
                            Some(next) => {
                                cur.push('\\');
                                cur.push(next);
                                chars.next();
                            }
                            None => return Err("trailing backslash in double quote".into()),
                        }
                    } else {
                        cur.push(c);
                    }
                }
                if !closed {
                    return Err("unterminated double quote".into());
                }
            }
            '\\' => {
                in_word = true;
                match chars.next() {
                    Some(next) => cur.push(next),
                    None => return Err("trailing backslash".into()),
                }
            }
            other => {
                in_word = true;
                cur.push(other);
            }
        }
    }
    if in_word {
        words.push(cur);
    }
    Ok(words)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalize_empty_and_dot() {
        assert_eq!(normalize_remote(""), ".");
        assert_eq!(normalize_remote("."), ".");
        assert_eq!(normalize_remote("/"), "/");
        assert_eq!(normalize_remote("///"), "/");
    }

    #[test]
    fn normalize_redundant_slashes() {
        assert_eq!(normalize_remote("/a//b///c"), "/a/b/c");
        assert_eq!(normalize_remote("a//b"), "a/b");
        assert_eq!(normalize_remote("/a/./b/"), "/a/b");
    }

    #[test]
    fn normalize_dotdot_root() {
        assert_eq!(normalize_remote("/../a"), "/a");
        assert_eq!(normalize_remote("/a/../../b"), "/b");
        assert_eq!(normalize_remote("/a/b/.."), "/a");
        assert_eq!(normalize_remote("/.."), "/");
    }

    #[test]
    fn normalize_dotdot_relative() {
        assert_eq!(normalize_remote("a/b/../c"), "a/c");
        assert_eq!(normalize_remote("../a"), "../a");
        assert_eq!(normalize_remote("a/../../b"), "../b");
    }

    #[test]
    fn join_relative_and_absolute() {
        assert_eq!(join_remote("/a/b", "c/d"), "/a/b/c/d");
        assert_eq!(join_remote("/a/b", "/x"), "/x");
        assert_eq!(join_remote("/a/b/", "c"), "/a/b/c");
        assert_eq!(join_remote("/a/b", ""), "/a/b");
        assert_eq!(join_remote("/a/b", "."), "/a/b");
        assert_eq!(join_remote("/a/b", "../c"), "/a/c");
    }

    #[test]
    fn join_tilde_and_base_dot() {
        assert_eq!(join_remote("/a/b", "~/x"), "~/x");
        assert_eq!(join_remote(".", "c/d"), "c/d");
        assert_eq!(join_remote("", "c/d"), "c/d");
    }

    #[test]
    fn join_spec_table() {
        let base = "/a/b";
        assert_eq!(join_remote(base, ""), "/a/b");
        assert_eq!(join_remote(base, "."), "/a/b");
        assert_eq!(join_remote(base, "c/d"), "/a/b/c/d");
        assert_eq!(join_remote(base, "../c"), "/a/c");
        assert_eq!(join_remote(base, "/x"), "/x");
        assert_eq!(join_remote(base, "~/x"), "~/x");
    }

    #[test]
    fn join_whitespace_and_unicode() {
        assert_eq!(join_remote("/a b", "c d.txt"), "/a b/c d.txt");
        assert_eq!(
            join_remote("/中文/目录", "文件 名.txt"),
            "/中文/目录/文件 名.txt"
        );
    }

    #[test]
    fn dirname_cases() {
        assert_eq!(dirname("/a/b/c"), "/a/b");
        assert_eq!(dirname("/a/b/c/"), "/a/b");
        assert_eq!(dirname("/"), "/");
        assert_eq!(dirname("file.txt"), ".");
        assert_eq!(dirname(""), ".");
    }

    #[test]
    fn basename_cases() {
        assert_eq!(basename("/a/b/c"), "c");
        assert_eq!(basename("/a/b/c/"), "c");
        assert_eq!(basename("/"), "");
        assert_eq!(basename("file.txt"), "file.txt");
        assert_eq!(basename("中文 文件.txt"), "中文 文件.txt");
    }

    #[test]
    fn split_path_cases() {
        assert_eq!(split_path("/a/b/c.txt"), ("/a/b".into(), "c.txt".into()));
        assert_eq!(split_path("/"), ("/".into(), "".into()));
        assert_eq!(split_path("x"), (".".into(), "x".into()));
    }

    #[test]
    fn glob_star_and_question() {
        assert!(glob_match("*.rs", "crates/foo.rs"));
        assert!(glob_match("?.txt", "a.txt"));
        assert!(!glob_match("?.txt", "ab.txt"));
        assert!(!glob_match("*.txt", "a/b/c.rs"));
    }

    #[test]
    fn glob_double_star_nested() {
        assert!(glob_match("**/*.rs", "a/b/c.rs"));
        assert!(glob_match("**/*.rs", "c.rs"));
        assert!(glob_match("a/**/c", "a/b/d/c"));
        assert!(!glob_match("a/*/c", "a/b/d/c"));
    }

    #[test]
    fn glob_character_classes() {
        assert!(glob_match("[ab]*.txt", "a1.txt"));
        assert!(glob_match("[!ab]*.txt", "c1.txt"));
        assert!(!glob_match("[!ab]*.txt", "a1.txt"));
    }

    #[test]
    fn glob_case_sensitivity_switch() {
        assert!(!glob_match("*.TXT", "readme.txt"));
        assert!(glob_match_case("*.TXT", "readme.txt", false));
        assert!(glob_match_case("*.TXT", "README.TXT", true));
    }

    #[test]
    fn glob_absolute_and_nested_names() {
        assert!(glob_match("/a/*/c", "/a/b/c"));
        assert!(!glob_match("/a/*/c", "/a/b/d/c"));
        assert!(glob_match("*.log", "sub1/b.log"));
        assert!(glob_match("中文*", "sub1/中文-测试.txt"));
    }

    #[test]
    fn glob_to_matcher_errors_and_literal_fallback() {
        assert!(glob_to_matcher("[unclosed").is_err());
        assert!(!glob_match("[unclosed", "file"));
        assert!(glob_match("exact.txt", "exact.txt"));
    }

    #[test]
    fn has_glob_detection() {
        assert!(has_glob("a*b"));
        assert!(has_glob("a?b"));
        assert!(has_glob("a[bc]"));
        assert!(!has_glob("a.txt"));
        assert!(!has_glob("中文 文件.txt"));
    }

    #[test]
    fn split_words_simple() {
        assert_eq!(split_words("ls -la /tmp").unwrap(), ["ls", "-la", "/tmp"]);
        assert_eq!(split_words("   a\t b  ").unwrap(), ["a", "b"]);
        assert_eq!(split_words("").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn split_words_quotes() {
        assert_eq!(
            split_words("\"hello world.txt\" 'a b'").unwrap(),
            ["hello world.txt", "a b"]
        );
        assert_eq!(
            split_words("get '中文 文件.txt'").unwrap(),
            ["get", "中文 文件.txt"]
        );
        assert_eq!(
            split_words("set prompt \"\\u@\\h:\\p> \"").unwrap(),
            ["set", "prompt", "\\u@\\h:\\p> "]
        );
    }

    #[test]
    fn split_words_escapes() {
        assert_eq!(split_words("hello\\ world").unwrap(), ["hello world"]);
        assert_eq!(split_words("\"a\\\"b\\\\c\\$d\"").unwrap(), ["a\"b\\c$d"]);
        assert_eq!(split_words("\"a\\nb\"").unwrap(), ["a\\nb"]);
    }

    #[test]
    fn split_words_comments() {
        assert_eq!(split_words("ls -la # comment").unwrap(), ["ls", "-la"]);
        assert_eq!(split_words("# only comment").unwrap(), Vec::<String>::new());
        assert_eq!(split_words("echo a#b").unwrap(), ["echo", "a#b"]);
    }

    #[test]
    fn split_words_errors() {
        assert!(split_words("\"unclosed").is_err());
        assert!(split_words("'unclosed").is_err());
        assert!(split_words("trailing\\").is_err());
    }

    #[test]
    fn expand_tilde_paths() {
        let home = std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .unwrap_or_default();
        assert_eq!(expand_tilde("~"), home);
        assert_eq!(expand_tilde("~/a/b"), home.join("a/b"));
        assert_eq!(
            expand_tilde("/abs/path"),
            std::path::PathBuf::from("/abs/path")
        );
    }
}
