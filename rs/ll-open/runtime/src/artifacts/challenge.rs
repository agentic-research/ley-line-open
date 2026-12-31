//! `WWW-Authenticate` as RFC 9110 writes it (§11.6.1): what a registry's
//! `401` asks for (bead `ley-line-open-97b636`).
//!
//! ```text
//! WWW-Authenticate = #challenge
//! challenge        = auth-scheme [ 1*SP ( token68 / #auth-param ) ]
//! auth-param       = token BWS "=" BWS ( token / quoted-string )
//! ```
//!
//! A comma separates both challenges and one challenge's parameters, so
//! `Basic realm="a", Bearer realm="b"` is two challenges and
//! `Bearer realm="b", service="s"` is one. The field is read whole or
//! refused: a part it cannot read may be the part that mattered.

/// One challenge of the field.
#[derive(Debug, PartialEq, Eq)]
struct Challenge {
    /// As written; a scheme is compared without case.
    scheme: String,
    /// `auth-param`s in order, their names lowercased, their values unquoted.
    parameters: Vec<(String, String)>,
}

/// What an anonymous token request takes from a bearer challenge.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Bearer {
    pub(super) realm: String,
    pub(super) service: Option<String>,
}

/// The one `Bearer` challenge of `field`, wherever it stands in the list. An
/// error completes the sentence "the registry's authentication challenge …".
pub(super) fn bearer(field: &[u8]) -> Result<Bearer, String> {
    let challenges = Reader { rest: field }.challenges()?;
    let mut bearers = challenges
        .iter()
        .filter(|challenge| challenge.scheme.eq_ignore_ascii_case("bearer"));
    let Some(bearer) = bearers.next() else {
        let schemes: Vec<&str> = challenges.iter().map(|c| c.scheme.as_str()).collect();
        return Err(format!("names {schemes:?} and no Bearer"));
    };
    if bearers.next().is_some() {
        return Err("names Bearer twice".into());
    }
    let parameter = |name: &str| {
        bearer
            .parameters
            .iter()
            .find(|(named, _)| named == name)
            .map(|(_, value)| value.clone())
    };
    Ok(Bearer {
        realm: parameter("realm").ok_or("names no realm")?,
        service: parameter("service"),
    })
}

/// Reads the field from its start; `rest` is what is left.
struct Reader<'a> {
    rest: &'a [u8],
}

impl Reader<'_> {
    fn challenges(mut self) -> Result<Vec<Challenge>, String> {
        let mut challenges: Vec<Challenge> = Vec::new();
        // Whether the last challenge may take a parameter: its scheme was
        // followed by a space and not by a token68.
        let mut open = false;
        loop {
            self.skip_space();
            let Some(&next) = self.rest.first() else {
                return Ok(challenges);
            };
            // The list rule (§5.6.1.2): a recipient ignores empty elements.
            if next == b',' {
                self.rest = &self.rest[1..];
                continue;
            }
            let name = self.token("a scheme or a parameter name")?;
            match challenges.last_mut() {
                Some(challenge) if open && self.at_equals() => {
                    self.parameter(name, challenge)?;
                }
                _ => {
                    let spaced = self.rest.first() == Some(&b' ');
                    let mut challenge = Challenge {
                        scheme: name,
                        parameters: Vec::new(),
                    };
                    self.skip_space();
                    open = spaced && !self.token68();
                    if open && !matches!(self.rest.first(), None | Some(b',')) {
                        let name = self.token("a parameter name")?;
                        self.parameter(name, &mut challenge)?;
                    }
                    challenges.push(challenge);
                }
            }
            self.skip_space();
            if !matches!(self.rest.first(), None | Some(b',')) {
                return Err(self.unreadable("a comma"));
            }
        }
    }

    /// `= value`, after the parameter's name.
    fn parameter(&mut self, name: String, challenge: &mut Challenge) -> Result<(), String> {
        if !self.at_equals() {
            return Err(self.unreadable("\"=\""));
        }
        self.skip_space();
        self.rest = &self.rest[1..];
        self.skip_space();
        let value = if self.rest.first() == Some(&b'"') {
            self.quoted()?
        } else {
            self.token("a parameter's value")?
        };
        let name = name.to_ascii_lowercase();
        // §11.2: a parameter's name occurs once in a challenge.
        if challenge.parameters.iter().any(|(named, _)| *named == name) {
            return Err(format!("names {name:?} twice in one challenge"));
        }
        challenge.parameters.push((name, value));
        Ok(())
    }

    /// Whether `=` is next, after optional whitespace.
    fn at_equals(&self) -> bool {
        after(self.rest, is_space).first() == Some(&b'=')
    }

    fn skip_space(&mut self) {
        self.rest = after(self.rest, is_space);
    }

    fn token(&mut self, expected: &str) -> Result<String, String> {
        let length = run(self.rest, is_token);
        if length == 0 {
            return Err(self.unreadable(expected));
        }
        let (token, rest) = self.rest.split_at(length);
        self.rest = rest;
        Ok(token.iter().map(|byte| *byte as char).collect())
    }

    /// Skip a token68, which nothing here reads, when one is next: its
    /// characters and any `=` padding, up to a comma or the end.
    fn token68(&mut self) -> bool {
        let length = run(self.rest, is_token68);
        let padding = after(&self.rest[length..], |byte| byte == b'=');
        let end = after(padding, is_space);
        let found = length > 0 && matches!(end.first(), None | Some(b','));
        if found {
            self.rest = end;
        }
        found
    }

    /// A quoted-string's value (§5.6.4), each quoted-pair as its character.
    fn quoted(&mut self) -> Result<String, String> {
        let mut value = Vec::new();
        let mut bytes = self.rest.iter().copied().enumerate().skip(1);
        while let Some((at, byte)) = bytes.next() {
            let byte = match byte {
                b'"' => {
                    self.rest = &self.rest[at + 1..];
                    return String::from_utf8(value)
                        .map_err(|_| "holds a quoted value that is not UTF-8".into());
                }
                b'\\' => match bytes.next() {
                    Some((_, escaped)) => escaped,
                    None => break,
                },
                byte => byte,
            };
            if byte != b'\t' && byte.is_ascii_control() {
                return Err("holds a control character in a quoted value".into());
            }
            value.push(byte);
        }
        Err("holds a quoted value that does not end".into())
    }

    fn unreadable(&self, expected: &str) -> String {
        format!(
            "is not readable at {:?} ({expected} belongs there)",
            String::from_utf8_lossy(self.rest)
        )
    }
}

/// `bytes` past its leading run of `kind`.
fn after(bytes: &[u8], kind: impl Fn(u8) -> bool) -> &[u8] {
    &bytes[run(bytes, kind)..]
}

/// How many bytes at the start of `bytes` are `kind`.
fn run(bytes: &[u8], kind: impl Fn(u8) -> bool) -> usize {
    bytes.iter().take_while(|byte| kind(**byte)).count()
}

/// `OWS` and `BWS`.
fn is_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t')
}

/// `tchar` (§5.6.2).
fn is_token(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte)
}

/// A `token68` character before its padding (§11.2).
fn is_token68(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || b"-._~+/".contains(&byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn read(field: &str) -> Vec<(String, Vec<(String, String)>)> {
        Reader {
            rest: field.as_bytes(),
        }
        .challenges()
        .unwrap_or_else(|why| panic!("{field}: {why}"))
        .into_iter()
        .map(|challenge| (challenge.scheme, challenge.parameters))
        .collect()
    }

    fn challenge(scheme: &str, parameters: &[(&str, &str)]) -> (String, Vec<(String, String)>) {
        let owned = |(name, value): &(&str, &str)| (name.to_string(), value.to_string());
        (scheme.to_string(), parameters.iter().map(owned).collect())
    }

    #[test]
    fn a_field_is_read_as_its_challenges() {
        for (field, expected) in [
            ("", vec![]),
            (" , ,\t", vec![]),
            (
                r#"Bearer realm="https://ghcr.io/token",service="ghcr.io",scope="repository:a/b:pull,push""#,
                vec![challenge(
                    "Bearer",
                    &[
                        ("realm", "https://ghcr.io/token"),
                        ("service", "ghcr.io"),
                        ("scope", "repository:a/b:pull,push"),
                    ],
                )],
            ),
            (
                "bearer  Realm\t=  \"https://r/token\" ,, SERVICE=r.io,",
                vec![challenge(
                    "bearer",
                    &[("realm", "https://r/token"), ("service", "r.io")],
                )],
            ),
            (
                r#"Basic realm="r", Bearer realm="https://r/token",service="r""#,
                vec![
                    challenge("Basic", &[("realm", "r")]),
                    challenge("Bearer", &[("realm", "https://r/token"), ("service", "r")]),
                ],
            ),
            (
                "Negotiate, NTLM TlRMTVNTUAAB+/==\t, Bearer , realm=\"b\"",
                vec![
                    challenge("Negotiate", &[]),
                    challenge("NTLM", &[]),
                    challenge("Bearer", &[("realm", "b")]),
                ],
            ),
            // A padded token68, not a parameter without a value.
            ("Bearer realm=", vec![challenge("Bearer", &[])]),
            (
                r#"Bearer realm="a \"b\", c\\d\e","#,
                vec![challenge("Bearer", &[("realm", r#"a "b", c\de"#)])],
            ),
            (
                "Bearer realm=\"\t\u{e9}\"",
                vec![challenge("Bearer", &[("realm", "\t\u{e9}")])],
            ),
        ] {
            assert_eq!(read(field), expected, "{field}");
        }
    }

    #[test]
    fn a_field_the_grammar_does_not_write_is_refused() {
        for field in [
            r#"Bearer realm="unterminated"#,
            r#"Bearer realm="ends in a backslash\"#,
            r#"Bearer realm="a" service="b""#,
            r#"Bearer realm="a", service"b""#,
            r#"Bearer realm="a", service=,"#,
            r#"Bearer realm="a", service="b"c"#,
            r#"Bearer realm "a""#,
            r#"Bearer "realm"="a""#,
            r#"="a""#,
            r#""Bearer" realm="a""#,
            // Parameters belong to a scheme a space follows, and a token68
            // is a challenge's whole content.
            r#"realm="a""#,
            r#"Bearer,realm="a""#,
            "Bearer\trealm=a",
            r#"Bearer abc=, realm="a""#,
            "Bearer realm=\"a\nb\"",
            "Bearer realm=\"a\\\u{7f}\"",
        ] {
            assert!(bearer(field.as_bytes()).is_err(), "{field:?}");
        }
        assert!(bearer(b"Bearer realm=\"\xff\"").is_err());
    }

    #[test]
    fn the_one_bearer_challenge_is_taken_wherever_it_stands() {
        let taken = Ok(Bearer {
            realm: "https://r/token".into(),
            service: Some("r".into()),
        });
        for field in [
            r#"Bearer realm="https://r/token",service="r""#,
            r#"Basic realm="r", BEARER realm="https://r/token",service="r""#,
            r#"Bearer service="r",realm="https://r/token", Basic realm="b",service="b""#,
        ] {
            assert_eq!(bearer(field.as_bytes()), taken, "{field}");
        }
        assert_eq!(bearer(b"Bearer realm=\"r\"").unwrap().service, None);
        for (field, why) in [
            ("", "no Bearer"),
            (r#"Basic realm="r""#, r#"["Basic"] and no Bearer"#),
            (r#"Bearer realm="a", Bearer realm="b""#, "Bearer twice"),
            (r#"Bearer service="r""#, "no realm"),
            (r#"Bearer realm="a", Realm="b""#, r#""realm" twice"#),
            (
                r#"Basic realm="a", realm="b", Bearer realm="c""#,
                r#""realm" twice"#,
            ),
            (
                "Bearer realm=a b",
                r#"is not readable at "b" (a comma belongs there)"#,
            ),
        ] {
            let refused = bearer(field.as_bytes()).expect_err(field);
            assert!(refused.contains(why), "{field}: {refused}");
        }
    }
}
