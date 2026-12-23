//! `.helmignore`: the files `helm package` leaves out (Helm's `pkg/ignore`).

use sreg_core::Error;

/// The rules of a chart, with the one Helm always applies.
#[derive(Debug)]
pub(super) struct IgnoreRules(Vec<Rule>);

#[derive(Debug)]
struct Rule {
    /// `!`: ignores what does not match.
    negated: bool,
    /// A trailing `/`: matches only directories.
    directory: bool,
    /// Whether the pattern has a `/` and so applies to the whole path.
    whole_path: bool,
    pattern: Vec<Token>,
}

/// A part of a pattern in the syntax of Go's `path/filepath.Match`.
#[derive(Debug)]
enum Token {
    Char(char),
    /// `?`: one character except `/`.
    One,
    /// `*`: any number of characters except `/`.
    Many,
    /// `[a-z]`, `[^a-z]`.
    Class {
        negated: bool,
        ranges: Vec<(char, char)>,
    },
}

impl IgnoreRules {
    pub(super) fn parse(text: &str) -> Result<Self, Error> {
        let text = text.trim_start_matches('\u{feff}');
        let mut rules = Vec::new();
        for line in text.lines().chain(["templates/.?*"]) {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let rule = line.strip_prefix('!').unwrap_or(line);
            let path = rule.strip_suffix('/').unwrap_or(rule);
            let pattern = (!line.contains("**"))
                .then_some(path.trim_start_matches('/'))
                .and_then(compile)
                .ok_or_else(|| {
                    Error::InvalidInput(format!("`{line}` in .helmignore is not a valid pattern"))
                })?;
            rules.push(Rule {
                negated: line.starts_with('!'),
                directory: rule.ends_with('/'),
                whole_path: path.contains('/'),
                pattern,
            });
        }
        Ok(IgnoreRules(rules))
    }

    /// Whether a file or directory is left out; `path` is relative to the chart.
    pub(super) fn ignores(&self, path: &str, is_directory: bool) -> bool {
        let name = path.rsplit('/').next().unwrap_or(path);
        self.0.iter().any(|rule| {
            let subject = if rule.whole_path { path } else { name };
            let subject: Vec<char> = subject.chars().collect();
            let matched = (is_directory || !rule.directory) && matches(&rule.pattern, &subject);
            matched != rule.negated
        })
    }
}

/// `None` for a malformed pattern.
fn compile(pattern: &str) -> Option<Vec<Token>> {
    let mut tokens = Vec::new();
    let mut chars = pattern.chars().peekable();
    while let Some(c) = chars.next() {
        tokens.push(match c {
            '*' => Token::Many,
            '?' => Token::One,
            '\\' => Token::Char(chars.next()?),
            '[' => {
                let negated = chars.next_if_eq(&'^').is_some();
                let mut ranges = Vec::new();
                let bound = |chars: &mut std::iter::Peekable<std::str::Chars>| match chars.next()? {
                    '-' | ']' => None,
                    '\\' => chars.next(),
                    c => Some(c),
                };
                while ranges.is_empty() || chars.next_if_eq(&']').is_none() {
                    let low = bound(&mut chars)?;
                    let high = match chars.next_if_eq(&'-') {
                        Some(_) => bound(&mut chars)?,
                        None => low,
                    };
                    ranges.push((low, high));
                }
                Token::Class { negated, ranges }
            }
            c => Token::Char(c),
        });
    }
    Some(tokens)
}

fn matches(pattern: &[Token], text: &[char]) -> bool {
    // Where to try again when what follows the last `*` does not match.
    let mut retry: Option<(usize, usize)> = None;
    let (mut p, mut t) = (0, 0);
    loop {
        let matched = match (pattern.get(p), text.get(t)) {
            (None, None) => return true,
            (Some(Token::Many), _) => {
                retry = Some((p + 1, t));
                p += 1;
                continue;
            }
            (Some(Token::Char(expected)), Some(c)) => expected == c,
            (Some(Token::One), Some(c)) => *c != '/',
            (Some(Token::Class { negated, ranges }), Some(c)) => {
                ranges.iter().any(|(low, high)| (low..=high).contains(&c)) != *negated
            }
            _ => false,
        };
        if matched {
            p += 1;
            t += 1;
            continue;
        }
        match retry {
            Some((after, start)) if text.get(start).is_some_and(|c| *c != '/') => {
                retry = Some((after, start + 1));
                (p, t) = (after, start + 1);
            }
            _ => return false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_follow_helm() {
        let rules = IgnoreRules::parse(
            "# comment\n\n.git/\n*.tmp\n/top.txt\ndocs/*.md\nlog?\n[a-c]x\n[^a-z]y\n\\*z\n",
        )
        .unwrap();
        for (path, is_directory) in [
            (".git", true),
            ("charts/x/.git", true),
            ("a.tmp", false),
            ("deep/er/a.tmp", false),
            ("top.txt", false),
            ("docs/a.md", false),
            ("log1", false),
            ("bx", false),
            ("1y", false),
            ("*z", false),
            ("templates/.hidden", false),
        ] {
            assert!(rules.ignores(path, is_directory), "{path}");
        }
        for path in [
            ".git",
            "Chart.yaml",
            "a.tmpl",
            "deep/top.txt",
            "docs/deep/a.md",
            "log",
            "dx",
            "by",
            "az",
            "templates/_helpers.tpl",
            ".helmignore",
        ] {
            assert!(!rules.ignores(path, false), "{path}");
        }

        // In Helm a negated rule leaves out everything that does not match it.
        let rules = IgnoreRules::parse("!*.yaml").unwrap();
        assert!(!rules.ignores("Chart.yaml", false));
        assert!(rules.ignores("README.md", false));

        for pattern in ["**/x", "[a", "[]", "[a-]", "a\\"] {
            assert!(IgnoreRules::parse(pattern).is_err(), "{pattern}");
        }
    }
}
