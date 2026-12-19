//! instance.env, read as data.
//!
//! run_instance.sh sources the file, so anything Bash accepts there runs. This
//! reader accepts the subset new_instance.sh writes and people edit by hand, and
//! gives each key the value Bash would, without executing anything: plain and
//! exported assignments, single, double and $'...' quoting, backslash escapes as
//! `printf %q` writes them, and comments. Anything whose value depends on running
//! code or on the environment, an expansion, a command substitution, a command, a
//! redirection, a glob or a tilde, is rejected with its line and column instead,
//! because inspection can only promise to agree with the launcher when it knows
//! the value the launcher will see.

use serde::Serialize;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Assignment {
    pub key: String,
    /// None for a bare `export KEY`, which marks the key without assigning it.
    pub value: Option<String>,
    pub exported: bool,
    pub line: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SyntaxError {
    pub line: usize,
    pub column: usize,
    /// Stable, for callers: expansion, command_substitution, control_operator,
    /// line_continuation, unterminated_quote, glob, tilde_expansion,
    /// unsupported_command, export_option, invalid_name, carriage_return,
    /// unsupported_escape.
    pub reason: &'static str,
    pub message: String,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct EnvFile {
    pub assignments: Vec<Assignment>,
}

impl EnvFile {
    pub fn parse(text: &str) -> Result<EnvFile, Vec<SyntaxError>> {
        let mut file = EnvFile::default();
        let mut errors = Vec::new();
        for (index, line) in text.split('\n').enumerate() {
            match parse_line(line, index + 1) {
                Ok(mut assignments) => file.assignments.append(&mut assignments),
                Err(err) => errors.push(err),
            }
        }
        if errors.is_empty() { Ok(file) } else { Err(errors) }
    }

    /// The value Bash would hold after sourcing: the last assignment wins, and a
    /// bare export does not change it.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.assignments
            .iter()
            .rev()
            .filter(|a| a.key == key)
            .find_map(|a| a.value.as_deref())
    }

    pub fn assigns(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    /// Bash's export attribute is sticky: an export anywhere in the file, before
    /// or after the assignment, exports the final value.
    pub fn exports(&self, key: &str) -> bool {
        self.assignments.iter().any(|a| a.key == key && a.exported)
    }

    /// Keys in first-assignment order, each once.
    pub fn keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = Vec::new();
        for a in &self.assignments {
            if !keys.contains(&a.key.as_str()) {
                keys.push(&a.key);
            }
        }
        keys
    }

    /// Keys assigned more than once, where an earlier value is silently replaced.
    pub fn duplicates(&self) -> Vec<&str> {
        let mut dups = Vec::new();
        for key in self.keys() {
            let count = self
                .assignments
                .iter()
                .filter(|a| a.key == key && a.value.is_some())
                .count();
            if count > 1 {
                dups.push(key);
            }
        }
        dups
    }
}

#[derive(Debug, Clone, Copy)]
struct Piece {
    ch: char,
    quoted: bool,
    column: usize,
    /// Stands for where a quote opened, so an empty "" or '' still counts as
    /// quoting: `A""=1` is a command named A=1 to Bash, not an assignment.
    marker: bool,
}

fn quote_marker(column: usize) -> Piece {
    Piece {
        ch: '\0',
        quoted: true,
        column,
        marker: true,
    }
}

type Word = Vec<Piece>;

fn err(line: usize, column: usize, reason: &'static str, message: impl Into<String>) -> SyntaxError {
    SyntaxError {
        line,
        column,
        reason,
        message: message.into(),
    }
}

fn is_blank(c: char) -> bool {
    c == ' ' || c == '\t'
}

/// Split one line into words, resolving quotes. Rejects every construct that is
/// never a plain value, wherever it appears.
fn split_words(line: &str, lineno: usize) -> Result<Vec<Word>, SyntaxError> {
    let chars: Vec<char> = line.chars().collect();
    let mut words = Vec::new();
    let mut i = 0;
    loop {
        while i < chars.len() && is_blank(chars[i]) {
            i += 1;
        }
        if i >= chars.len() || chars[i] == '#' {
            return Ok(words);
        }
        let mut word: Word = Vec::new();
        while i < chars.len() && !is_blank(chars[i]) {
            let c = chars[i];
            let column = i + 1;
            match c {
                '\r' => {
                    return Err(err(
                        lineno,
                        column,
                        "carriage_return",
                        "carriage return in instance.env; Bash would keep it in the value, convert the file to Unix line endings",
                    ));
                }
                '\'' => {
                    word.push(quote_marker(column));
                    i += 1;
                    let start = i;
                    while i < chars.len() && chars[i] != '\'' {
                        i += 1;
                    }
                    if i >= chars.len() {
                        return Err(err(
                            lineno,
                            column,
                            "unterminated_quote",
                            "single quote is not closed on this line; multi-line values are not supported",
                        ));
                    }
                    for (k, &ch) in chars[start..i].iter().enumerate() {
                        word.push(Piece {
                            ch,
                            quoted: true,
                            marker: false,
                            column: start + k + 1,
                        });
                    }
                    i += 1;
                }
                '"' => {
                    word.push(quote_marker(column));
                    i += 1;
                    loop {
                        if i >= chars.len() {
                            return Err(err(
                                lineno,
                                column,
                                "unterminated_quote",
                                "double quote is not closed on this line; multi-line values are not supported",
                            ));
                        }
                        let q = chars[i];
                        match q {
                            '"' => {
                                i += 1;
                                break;
                            }
                            '\\' if i + 1 < chars.len() && matches!(chars[i + 1], '$' | '`' | '"' | '\\') => {
                                word.push(Piece {
                                    ch: chars[i + 1],
                                    quoted: true,
                                    marker: false,
                                    column: i + 2,
                                });
                                i += 2;
                            }
                            '\\' if i + 1 >= chars.len() => {
                                return Err(err(
                                    lineno,
                                    i + 1,
                                    "line_continuation",
                                    "backslash at the end of a line continues it; multi-line values are not supported",
                                ));
                            }
                            '$' => {
                                return Err(err(
                                    lineno,
                                    i + 1,
                                    "expansion",
                                    "'$' inside double quotes expands a variable or runs a command; use single quotes for a literal value",
                                ));
                            }
                            '`' => {
                                return Err(err(
                                    lineno,
                                    i + 1,
                                    "command_substitution",
                                    "backquote inside double quotes runs a command",
                                ));
                            }
                            '\r' => {
                                return Err(err(
                                    lineno,
                                    i + 1,
                                    "carriage_return",
                                    "carriage return in instance.env; convert the file to Unix line endings",
                                ));
                            }
                            _ => {
                                word.push(Piece {
                                    ch: q,
                                    quoted: true,
                                    marker: false,
                                    column: i + 1,
                                });
                                i += 1;
                            }
                        }
                    }
                }
                '$' if i + 1 < chars.len() && chars[i + 1] == '\'' => {
                    word.push(quote_marker(column));
                    i = ansi_c(&chars, i + 2, lineno, column, &mut word)?;
                }
                '$' => {
                    return Err(err(
                        lineno,
                        column,
                        "expansion",
                        "'$' expands a variable or runs a command; inspection reads instance.env without either",
                    ));
                }
                '`' => {
                    return Err(err(lineno, column, "command_substitution", "backquote runs a command"));
                }
                '\\' => {
                    if i + 1 >= chars.len() {
                        return Err(err(
                            lineno,
                            column,
                            "line_continuation",
                            "backslash at the end of a line continues it; multi-line values are not supported",
                        ));
                    }
                    word.push(Piece {
                        ch: chars[i + 1],
                        quoted: true,
                        marker: false,
                        column: i + 2,
                    });
                    i += 2;
                }
                ';' | '&' | '|' | '(' | ')' => {
                    return Err(err(
                        lineno,
                        column,
                        "control_operator",
                        format!("'{c}' separates or groups commands; only assignments are read"),
                    ));
                }
                '<' | '>' => {
                    return Err(err(
                        lineno,
                        column,
                        "control_operator",
                        format!("'{c}' is a redirection; only assignments are read"),
                    ));
                }
                _ => {
                    word.push(Piece {
                        ch: c,
                        quoted: false,
                        marker: false,
                        column,
                    });
                    i += 1;
                }
            }
        }
        words.push(word);
    }
}

/// $'...', as `printf %q` writes control characters and, under the C locale,
/// every non-ASCII byte. Octal and hex escapes are bytes, so the whole string is
/// decoded as UTF-8 once it closes. Returns the index after the closing quote.
fn ansi_c(chars: &[char], mut i: usize, lineno: usize, open: usize, word: &mut Word) -> Result<usize, SyntaxError> {
    let mut bytes: Vec<u8> = Vec::new();
    loop {
        if i >= chars.len() {
            return Err(err(
                lineno,
                open,
                "unterminated_quote",
                "$'...' is not closed on this line",
            ));
        }
        let column = i + 1;
        match chars[i] {
            '\'' => break,
            '\\' => {
                let Some(&e) = chars.get(i + 1) else {
                    return Err(err(lineno, column, "unterminated_quote", "$'...' ends in a backslash"));
                };
                i += 2;
                let b: u8 = match e {
                    'a' => 0x07,
                    'b' => 0x08,
                    'e' | 'E' => 0x1b,
                    'f' => 0x0c,
                    'n' => b'\n',
                    'r' => b'\r',
                    't' => b'\t',
                    'v' => 0x0b,
                    '\\' => b'\\',
                    '\'' => b'\'',
                    '"' => b'"',
                    '?' => b'?',
                    '0'..='7' => {
                        let mut value = e.to_digit(8).unwrap_or(0);
                        let mut n = 1;
                        while n < 3 && i < chars.len() && chars[i].is_digit(8) {
                            value = value * 8 + chars[i].to_digit(8).unwrap_or(0);
                            i += 1;
                            n += 1;
                        }
                        (value & 0xff) as u8
                    }
                    'x' => {
                        let mut value = 0;
                        let mut n = 0;
                        while n < 2 && i < chars.len() && chars[i].is_ascii_hexdigit() {
                            value = value * 16 + chars[i].to_digit(16).unwrap_or(0);
                            i += 1;
                            n += 1;
                        }
                        if n == 0 {
                            return Err(err(lineno, column, "unsupported_escape", "\\x needs a hex digit"));
                        }
                        value as u8
                    }
                    _ => {
                        return Err(err(
                            lineno,
                            column,
                            "unsupported_escape",
                            format!("escape \\{e} in $'...' is not supported"),
                        ));
                    }
                };
                if b == 0 {
                    return Err(err(
                        lineno,
                        column,
                        "unsupported_escape",
                        "a NUL byte ends a Bash string early",
                    ));
                }
                bytes.push(b);
            }
            c => {
                let mut buf = [0u8; 4];
                bytes.extend_from_slice(c.encode_utf8(&mut buf).as_bytes());
                i += 1;
            }
        }
    }
    let text = String::from_utf8(bytes)
        .map_err(|_| err(lineno, open, "unsupported_escape", "$'...' does not decode to UTF-8"))?;
    for ch in text.chars() {
        word.push(Piece {
            ch,
            quoted: true,
            column: open,
            marker: false,
        });
    }
    Ok(i + 1)
}

fn is_name(s: &str) -> bool {
    let mut chars = s.chars();
    matches!(chars.next(), Some(c) if c == '_' || c.is_ascii_alphabetic())
        && chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

/// A word as NAME=VALUE, NAME being unquoted. None when it is not an assignment.
fn as_assignment(word: &Word) -> Option<(String, &[Piece])> {
    let eq = word.iter().position(|p| p.ch == '=' && !p.quoted)?;
    if word[..eq].iter().any(|p| p.quoted) {
        return None;
    }
    let name: String = word[..eq].iter().map(|p| p.ch).collect();
    Some((name, &word[eq + 1..]))
}

/// The value of an assignment, refusing the unquoted characters whose meaning
/// depends on the filesystem or the environment.
fn value_of(pieces: &[Piece], lineno: usize) -> Result<String, SyntaxError> {
    for (k, p) in pieces.iter().enumerate() {
        if p.quoted {
            continue;
        }
        match p.ch {
            // Bash expands a tilde at the start of an assignment's value and after
            // each unquoted colon, from $HOME or the password database.
            '~' if k == 0 || (pieces[k - 1].ch == ':' && !pieces[k - 1].quoted) => {
                return Err(err(
                    lineno,
                    p.column,
                    "tilde_expansion",
                    "an unquoted '~' here expands to a home directory; write the path out or quote it",
                ));
            }
            // Not expanded in a plain assignment, but they are in an export's
            // arguments on some Bash versions, so neither is accepted unquoted.
            '*' | '?' | '[' | '{' | '}' => {
                return Err(err(
                    lineno,
                    p.column,
                    "glob",
                    format!("unquoted '{}' may be expanded by Bash; quote the value", p.ch),
                ));
            }
            _ => {}
        }
    }
    Ok(pieces.iter().filter(|p| !p.marker).map(|p| p.ch).collect())
}

fn word_text(word: &Word) -> String {
    word.iter().filter(|p| !p.marker).map(|p| p.ch).collect()
}

fn parse_line(line: &str, lineno: usize) -> Result<Vec<Assignment>, SyntaxError> {
    let words = split_words(line, lineno)?;
    let Some(first) = words.first() else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    let first_unquoted = first.iter().all(|p| !p.quoted);
    if first_unquoted && word_text(first) == "export" {
        if words.len() == 1 {
            return Err(err(
                lineno,
                first[0].column,
                "unsupported_command",
                "a bare 'export' prints the environment; name the keys to export",
            ));
        }
        for word in &words[1..] {
            let column = word.first().map_or(1, |p| p.column);
            if word.first().is_some_and(|p| p.ch == '-' && !p.quoted) {
                return Err(err(
                    lineno,
                    column,
                    "export_option",
                    format!("export option '{}' is not supported", word_text(word)),
                ));
            }
            match as_assignment(word) {
                Some((name, value)) => {
                    check_name(&name, lineno, column)?;
                    out.push(Assignment {
                        key: name,
                        value: Some(value_of(value, lineno)?),
                        exported: true,
                        line: lineno,
                    });
                }
                None => {
                    let name = word_text(word);
                    if word.iter().any(|p| p.quoted) || !is_name(&name) {
                        return Err(err(
                            lineno,
                            column,
                            "invalid_name",
                            format!("'{name}' is not a variable name"),
                        ));
                    }
                    out.push(Assignment {
                        key: name,
                        value: None,
                        exported: true,
                        line: lineno,
                    });
                }
            }
        }
        return Ok(out);
    }
    for (k, word) in words.iter().enumerate() {
        let column = word.first().map_or(1, |p| p.column);
        match as_assignment(word) {
            Some((name, value)) => {
                check_name(&name, lineno, column)?;
                out.push(Assignment {
                    key: name,
                    value: Some(value_of(value, lineno)?),
                    exported: false,
                    line: lineno,
                });
            }
            None if k == 0 => {
                return Err(err(
                    lineno,
                    column,
                    "unsupported_command",
                    format!(
                        "'{}' is a command, not an assignment; instance.env is read, never run",
                        word_text(word)
                    ),
                ));
            }
            None => {
                // NAME=value command: Bash runs the command with NAME in its environment.
                return Err(err(
                    lineno,
                    column,
                    "unsupported_command",
                    format!(
                        "'{}' after an assignment runs as a command; quote the value if it contains spaces",
                        word_text(word)
                    ),
                ));
            }
        }
    }
    Ok(out)
}

fn check_name(name: &str, lineno: usize, column: usize) -> Result<(), SyntaxError> {
    if is_name(name) {
        return Ok(());
    }
    if let Some(stripped) = name.strip_suffix('+')
        && is_name(stripped)
    {
        return Err(err(
            lineno,
            column,
            "invalid_name",
            format!("'{name}=' appends to the existing value; assign it in full"),
        ));
    }
    Err(err(
        lineno,
        column,
        "invalid_name",
        format!("'{name}' is not a variable name"),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn one(text: &str) -> Assignment {
        let f = EnvFile::parse(text).unwrap();
        assert_eq!(f.assignments.len(), 1, "{text}");
        f.assignments[0].clone()
    }

    fn reason(text: &str) -> &'static str {
        EnvFile::parse(text).unwrap_err()[0].reason
    }

    #[test]
    fn plain_and_quoted() {
        assert_eq!(one("A=b").value.as_deref(), Some("b"));
        assert_eq!(one("A=").value.as_deref(), Some(""));
        assert_eq!(one("A=''").value.as_deref(), Some(""));
        assert_eq!(one("A='PRIME 4 Audio'").value.as_deref(), Some("PRIME 4 Audio"));
        assert_eq!(
            one(r#"A="x \"y\" \$z \\ \q""#).value.as_deref(),
            Some(r#"x "y" $z \ \q"#)
        );
        assert_eq!(one("A=a'b c'\"d\"").value.as_deref(), Some("ab cd"));
        assert_eq!(one("  A=1   # trailing").value.as_deref(), Some("1"));
        assert_eq!(one("A=x#y").value.as_deref(), Some("x#y"));
        assert_eq!(one("A=a=b").value.as_deref(), Some("a=b"));
    }

    #[test]
    fn printf_q_escapes() {
        // printf %q of "build/HeadRush Prime 5.2.0 Firmware Updater - Mac.zip"
        let a = one(r"FIRMWARE_IMG=build/HeadRush\ Prime\ 5.2.0\ Firmware\ Updater\ -\ Mac.zip");
        assert_eq!(
            a.value.as_deref(),
            Some("build/HeadRush Prime 5.2.0 Firmware Updater - Mac.zip")
        );
        assert_eq!(one(r"A=a\*b\~c\{d\}").value.as_deref(), Some("a*b~c{d}"));
        assert_eq!(one(r"A=\~/x").value.as_deref(), Some("~/x"));
        assert_eq!(one(r"A=$'a\nb\tc\x41\101\''").value.as_deref(), Some("a\nb\tcAA'"));
        // LC_ALL=C printf %q 'é'
        assert_eq!(one(r"A=$'\303\251'").value.as_deref(), Some("é"));
        assert_eq!(one(r#"A=""~/x"#).value.as_deref(), Some("~/x"));
        assert_eq!(one("A=x\"\"").value.as_deref(), Some("x"));
    }

    #[test]
    fn exports() {
        let f = EnvFile::parse("export MEM=2048\nSMP=2\nexport SMP\nCPU=max\n").unwrap();
        assert!(f.exports("MEM") && f.exports("SMP") && !f.exports("CPU"));
        assert_eq!(f.get("SMP"), Some("2"));
        let f = EnvFile::parse("export A B=1\nA=x").unwrap();
        assert!(f.exports("A") && f.exports("B"));
        assert_eq!(f.get("A"), Some("x"));
        let f = EnvFile::parse("A=1 B=2").unwrap();
        assert_eq!((f.get("A"), f.get("B")), (Some("1"), Some("2")));
    }

    #[test]
    fn last_assignment_wins() {
        let f = EnvFile::parse("A=1\nA=2\nexport A\n").unwrap();
        assert_eq!(f.get("A"), Some("2"));
        assert_eq!(f.duplicates(), vec!["A"]);
    }

    #[test]
    fn rejected() {
        assert_eq!(reason("A=$(touch /tmp/x)"), "expansion");
        assert_eq!(reason("A=`id`"), "command_substitution");
        assert_eq!(reason("A=\"`id`\""), "command_substitution");
        assert_eq!(reason("A=\"$HOME\""), "expansion");
        assert_eq!(reason("A=${B:-c}"), "expansion");
        assert_eq!(reason("A=$B"), "expansion");
        assert_eq!(reason("A=$\"x\""), "expansion");
        assert_eq!(reason("A=1; rm -rf /"), "control_operator");
        assert_eq!(reason("A=1 && id"), "control_operator");
        assert_eq!(reason("A=(1 2)"), "control_operator");
        assert_eq!(reason("A=1 >/tmp/x"), "control_operator");
        assert_eq!(reason("A=1 id"), "unsupported_command");
        assert_eq!(reason("echo hi"), "unsupported_command");
        assert_eq!(reason(". /etc/profile"), "unsupported_command");
        assert_eq!(reason("A+=1"), "invalid_name");
        assert_eq!(reason("1A=1"), "invalid_name");
        assert_eq!(reason("A='x"), "unterminated_quote");
        assert_eq!(reason("A=x\\"), "line_continuation");
        assert_eq!(reason("A=~/x"), "tilde_expansion");
        assert_eq!(reason("A=/a:~/b"), "tilde_expansion");
        assert_eq!(reason("A=*.img"), "glob");
        assert_eq!(reason("export -n A"), "export_option");
        assert_eq!(reason("export"), "unsupported_command");
        assert_eq!(reason("A=1\r"), "carriage_return");
        assert_eq!(reason("A=$'\\cA'"), "unsupported_escape");
        assert_eq!(reason("A=$'a\\0z'"), "unsupported_escape");
        assert_eq!(reason("A=$'\\303'"), "unsupported_escape");
        // Bash runs these as commands named A=value.
        assert_eq!(reason("A\"\"=value"), "unsupported_command");
        assert_eq!(reason("A''=value"), "unsupported_command");
        assert_eq!(reason("\"\"A=value"), "unsupported_command");
        assert_eq!(reason("\"\"export A=1"), "unsupported_command");
        assert_eq!(reason("export A''=1"), "invalid_name");
    }

    #[test]
    fn tilde_mid_value_is_literal() {
        assert_eq!(one("A=fw~1.img").value.as_deref(), Some("fw~1.img"));
        assert_eq!(one("A='~/x'").value.as_deref(), Some("~/x"));
    }

    #[test]
    fn errors_carry_position() {
        let e = EnvFile::parse("A=1\n\nB=$(id)\n").unwrap_err();
        assert_eq!((e[0].line, e[0].column), (3, 3));
    }
}
