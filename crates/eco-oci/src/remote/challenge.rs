//! The `WWW-Authenticate` header of a `401` (RFC 9110, 11.6.1).

use std::collections::BTreeMap;

/// One way to authenticate that a registry offers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Challenge {
    /// The scheme in lower case, `bearer` or `basic`.
    pub(crate) scheme: String,
    /// The parameters, their names in lower case.
    pub(crate) parameters: BTreeMap<String, String>,
}

/// Reads the challenges of one header, which can hold several. Reading stops at the first
/// malformed one.
pub(crate) fn parse(header: &str) -> Vec<Challenge> {
    let mut challenges: Vec<Challenge> = Vec::new();
    let mut rest = header;
    loop {
        rest = rest.trim_start_matches([' ', '\t', ',']);
        let Some((name, after)) = token(rest) else {
            return challenges;
        };
        let after_name = after.trim_start_matches([' ', '\t']);
        // `name=` continues the current challenge, a bare name starts the next one.
        let Some(value) = after_name.strip_prefix('=') else {
            challenges.push(Challenge {
                scheme: name.to_ascii_lowercase(),
                parameters: BTreeMap::new(),
            });
            rest = after_name;
            continue;
        };
        let value = value.trim_start_matches([' ', '\t']);
        let parsed = match value.strip_prefix('"') {
            Some(quoted) => unquote(quoted),
            None => token(value).map(|(value, after)| (value.to_owned(), after)),
        };
        let (Some((value, after)), Some(challenge)) = (parsed, challenges.last_mut()) else {
            return challenges;
        };
        challenge
            .parameters
            .entry(name.to_ascii_lowercase())
            .or_insert(value);
        rest = after;
    }
}

fn token(text: &str) -> Option<(&str, &str)> {
    let end = text
        .find(|c: char| !c.is_ascii_alphanumeric() && !"!#$%&'*+-.^_`|~:/?".contains(c))
        .unwrap_or(text.len());
    (end > 0).then(|| text.split_at(end))
}

/// The content of a quoted string, after its opening quote, and what follows it.
fn unquote(text: &str) -> Option<(String, &str)> {
    let mut value = String::new();
    let mut chars = text.char_indices();
    while let Some((i, c)) = chars.next() {
        match c {
            '"' => return Some((value, &text[i + 1..])),
            '\\' => value.push(chars.next()?.1),
            c => value.push(c),
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn challenge(scheme: &str, parameters: &[(&str, &str)]) -> Challenge {
        Challenge {
            scheme: scheme.into(),
            parameters: parameters
                .iter()
                .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
                .collect(),
        }
    }

    #[test]
    fn the_challenges_of_registries_are_read() {
        assert_eq!(
            parse(
                "Bearer realm=\"https://auth.docker.io/token\",service=\"registry.docker.io\",\
                 scope=\"repository:library/alpine:pull,push\""
            ),
            [challenge(
                "bearer",
                &[
                    ("realm", "https://auth.docker.io/token"),
                    ("service", "registry.docker.io"),
                    ("scope", "repository:library/alpine:pull,push"),
                ]
            )]
        );
        assert_eq!(
            parse("Basic realm=\"https://1234.dkr.ecr.eu-west-1.amazonaws.com/\",service=\"ecr.amazonaws.com\""),
            [challenge(
                "basic",
                &[
                    ("realm", "https://1234.dkr.ecr.eu-west-1.amazonaws.com/"),
                    ("service", "ecr.amazonaws.com"),
                ]
            )]
        );
    }

    #[test]
    fn unusual_spellings_are_read() {
        assert_eq!(
            parse("BEARER Realm = \"https://a.example/t\" , Service=plain, error=\"a \\\"b\\\"\""),
            [challenge(
                "bearer",
                &[
                    ("realm", "https://a.example/t"),
                    ("service", "plain"),
                    ("error", "a \"b\""),
                ]
            )]
        );
        assert_eq!(
            parse("Negotiate, Basic realm=\"r\", Bearer realm=\"https://a.example/t\""),
            [
                challenge("negotiate", &[]),
                challenge("basic", &[("realm", "r")]),
                challenge("bearer", &[("realm", "https://a.example/t")]),
            ]
        );
    }

    #[test]
    fn malformed_headers_end_the_reading() {
        assert_eq!(parse(""), []);
        assert_eq!(parse("=\"x\""), []);
        assert_eq!(parse("realm=\"x\""), []);
        assert_eq!(
            parse("Bearer realm=\"unterminated"),
            [challenge("bearer", &[])]
        );
    }
}
