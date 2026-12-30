//! Ordered include/exclude filter engine (WBS T6.3, SPEC §5.8).
//!
//! Rules are evaluated strictly in command-line appearance order. A path that
//! matches no rule is treated as included; the last matching rule wins. Directory
//! paths are matched with a trailing `/` appended.

use moftp_core::error::{Error, Result};
use regex::Regex;
use tokio::io::AsyncBufReadExt;

/// Whether a rule includes or excludes a matching path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterKind {
    Include,
    Exclude,
}

/// Compiled matcher backing a [`FilterRule`].
#[derive(Clone, Debug)]
pub enum FilterMatcher {
    Regex(Regex),
    Glob(globset::GlobMatcher),
}

impl FilterMatcher {
    /// Compile an extended regular expression (`-i` / `-x` / `*-rx-from`).
    pub fn regex(pattern: &str) -> Result<Self> {
        Regex::new(pattern)
            .map(Self::Regex)
            .map_err(|e| Error::Command(format!("invalid regular expression '{pattern}': {e}")))
    }

    /// Compile a glob pattern (`-I` / `-X` / `*-glob-from`).
    /// `literal_separator(false)` is the default in `globset`, so `*.log`
    /// matches nested paths just like lftp's exclude-glob.
    pub fn glob(pattern: &str) -> Result<Self> {
        let matcher = globset::Glob::new(pattern)
            .map_err(|e| Error::Command(format!("invalid glob '{pattern}': {e}")))?
            .compile_matcher();
        Ok(Self::Glob(matcher))
    }

    pub fn matches(&self, text: &str) -> bool {
        match self {
            Self::Regex(rx) => rx.is_match(text),
            Self::Glob(g) => g.is_match(text),
        }
    }
}

/// A single ordered filter rule.
#[derive(Clone, Debug)]
pub struct FilterRule {
    pub kind: FilterKind,
    pub matcher: FilterMatcher,
    pub pattern: String,
}

impl FilterRule {
    pub fn new(kind: FilterKind, matcher: FilterMatcher, pattern: impl Into<String>) -> Self {
        Self {
            kind,
            matcher,
            pattern: pattern.into(),
        }
    }

    pub fn matches(&self, text: &str) -> bool {
        self.matcher.matches(text)
    }
}

/// Result of applying an ordered rule set to one path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterMatch {
    Include,
    Exclude,
    NoMatch,
}

impl FilterMatch {
    pub fn is_excluded(self) -> bool {
        self == Self::Exclude
    }
}

/// Evaluate `rules` in order against `path` (relative to the mirror root).
/// Directories are matched with a trailing `/`.
pub fn apply_filters(rules: &[FilterRule], path: &str, is_dir: bool) -> FilterMatch {
    let text = if is_dir {
        format!("{}/", path.trim_end_matches('/'))
    } else {
        path.to_string()
    };
    let mut result = FilterMatch::NoMatch;
    for rule in rules {
        if rule.matches(&text) {
            result = match rule.kind {
                FilterKind::Include => FilterMatch::Include,
                FilterKind::Exclude => FilterMatch::Exclude,
            };
        }
    }
    result
}

/// Convenience wrapper for [`apply_filters`].
pub fn is_excluded(rules: &[FilterRule], path: &str, is_dir: bool) -> bool {
    apply_filters(rules, path, is_dir).is_excluded()
}

/// Expand a `--*-from=FILE` file into one rule per line, preserving line order.
/// Empty lines and lines starting with `#` (after trimming) are ignored.
pub async fn load_rules_from_file(
    kind: FilterKind,
    matcher_kind: FromMatcherKind,
    path: &std::path::Path,
) -> Result<Vec<FilterRule>> {
    let file = tokio::fs::File::open(path)
        .await
        .map_err(|e| Error::Command(format!("cannot read filter file {}: {e}", path.display())))?;
    let mut reader = tokio::io::BufReader::new(file);
    let mut line = String::new();
    let mut rules = Vec::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).await.map_err(|e| {
            Error::Command(format!("cannot read filter file {}: {e}", path.display()))
        })?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let matcher = match matcher_kind {
            FromMatcherKind::Regex => FilterMatcher::regex(trimmed)?,
            FromMatcherKind::Glob => FilterMatcher::glob(trimmed)?,
        };
        rules.push(FilterRule::new(kind, matcher, trimmed));
    }
    Ok(rules)
}

/// Selects the matcher used when expanding a `*--from` option.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FromMatcherKind {
    Regex,
    Glob,
}

/// Synchronous variant of [`load_rules_from_file`] (used by `parse_mirror_args`).
pub fn load_rules_from_file_sync(
    kind: FilterKind,
    matcher_kind: FromMatcherKind,
    path: &std::path::Path,
) -> Result<Vec<FilterRule>> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Error::Command(format!("cannot read filter file {}: {e}", path.display())))?;
    parse_rules_text(kind, matcher_kind, &text)
}

/// Parse filter lines (ignoring blank lines and `#` comments).
pub fn parse_rules_text(
    kind: FilterKind,
    matcher_kind: FromMatcherKind,
    text: &str,
) -> Result<Vec<FilterRule>> {
    let mut rules = Vec::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let matcher = match matcher_kind {
            FromMatcherKind::Regex => FilterMatcher::regex(trimmed)?,
            FromMatcherKind::Glob => FilterMatcher::glob(trimmed)?,
        };
        rules.push(FilterRule::new(kind, matcher, trimmed));
    }
    Ok(rules)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rx(p: &str) -> FilterRule {
        FilterRule::new(FilterKind::Exclude, FilterMatcher::regex(p).unwrap(), p)
    }
    fn inc_rx(p: &str) -> FilterRule {
        FilterRule::new(FilterKind::Include, FilterMatcher::regex(p).unwrap(), p)
    }
    fn glob(p: &str) -> FilterRule {
        FilterRule::new(FilterKind::Exclude, FilterMatcher::glob(p).unwrap(), p)
    }
    fn inc_glob(p: &str) -> FilterRule {
        FilterRule::new(FilterKind::Include, FilterMatcher::glob(p).unwrap(), p)
    }

    #[test]
    fn no_match_means_include() {
        let rules = vec![rx("\\.log$")];
        assert_eq!(apply_filters(&rules, "a.txt", false), FilterMatch::NoMatch);
        assert!(!is_excluded(&rules, "a.txt", false));
        assert!(is_excluded(&rules, "a.log", false));
    }

    #[test]
    fn later_rule_overrides_earlier_rule() {
        let rules = vec![glob("*.log"), inc_glob("**/keep.log")];
        assert!(!is_excluded(&rules, "keep.log", false));
        assert!(!is_excluded(&rules, "sub/keep.log", false));
        assert!(is_excluded(&rules, "sub/other.log", false));

        // Last rule wins even when it excludes again.
        let rules = vec![glob("*.log"), inc_glob("**/keep.log"), rx("\\.log$")];
        assert!(is_excluded(&rules, "keep.log", false));
        assert!(is_excluded(&rules, "sub/keep.log", false));
    }

    #[test]
    fn directory_paths_get_trailing_slash() {
        let rules = vec![rx("^sub/$"), rx("^top$")];
        assert!(is_excluded(&rules, "sub", true));
        assert!(!is_excluded(&rules, "sub", false));
        assert!(!is_excluded(&rules, "top", true));
        assert!(is_excluded(&rules, "top", false));

        let rules = vec![glob("dir*/")];
        assert!(is_excluded(&rules, "dir1", true));
        assert!(!is_excluded(&rules, "dir1/file", false));
    }

    #[test]
    fn include_then_exclude_on_directory_tree() {
        let rules = vec![inc_rx("^keep"), rx("^keep/secret")];
        assert!(!is_excluded(&rules, "keep", true));
        assert!(!is_excluded(&rules, "keep/ok.txt", false));
        assert!(is_excluded(&rules, "keep/secret.txt", false));
        // Directory text is `keep/secret/` which also matches `^keep/secret`.
        assert!(is_excluded(&rules, "keep/secret", true));
        let rules = vec![inc_rx("^keep"), rx("^keep/secret/")];
        assert!(is_excluded(&rules, "keep/secret", true));
    }

    #[test]
    fn from_file_expands_in_line_order() {
        let rules = parse_rules_text(
            FilterKind::Exclude,
            FromMatcherKind::Glob,
            "# comment\n\n*.log\n  # another\n*.tmp\n",
        )
        .unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].pattern, "*.log");
        assert_eq!(rules[1].pattern, "*.tmp");
    }
}
