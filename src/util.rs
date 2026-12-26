//! Small shared helpers: duration parsing and a stable content hash.

use std::time::Duration;

use crate::error::{Error, Result};

/// Split a runtime command such as `go run` or `"C:\\Program Files\\Python\\python.exe" -u`
/// into program and arguments, honouring quotes.
///
/// On Unix the rules are those of a POSIX shell without expansions: single
/// quotes are literal, a backslash escapes the next character (inside double
/// quotes only `\\`, `"`, `$` and `` ` ``). On Windows a backslash is a plain
/// character, since it separates path components, and only double quotes
/// group words.
pub fn split_command(command: &str) -> Result<Vec<String>> {
    split_command_as(command, cfg!(unix))
}

pub(crate) fn split_command_as(command: &str, posix: bool) -> Result<Vec<String>> {
    let unterminated = || {
        Error::Config(format!(
            "Invalid runtime command '{}': unterminated quote",
            command
        ))
    };
    let mut words = Vec::new();
    let mut word = String::new();
    // A quoted empty string (`""`) still makes a word.
    let mut started = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            c if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            '\'' if posix => {
                started = true;
                loop {
                    match chars.next() {
                        Some('\'') => break,
                        Some(c) => word.push(c),
                        None => return Err(unterminated()),
                    }
                }
            }
            '"' => {
                started = true;
                loop {
                    match chars.next() {
                        Some('"') => break,
                        Some('\\') if posix => match chars.next() {
                            Some(e @ ('\\' | '"' | '$' | '`')) => word.push(e),
                            Some(e) => {
                                word.push('\\');
                                word.push(e);
                            }
                            None => return Err(unterminated()),
                        },
                        Some(c) => word.push(c),
                        None => return Err(unterminated()),
                    }
                }
            }
            '\\' if posix => {
                started = true;
                if let Some(e) = chars.next() {
                    word.push(e);
                } else {
                    word.push('\\');
                }
            }
            c => {
                started = true;
                word.push(c);
            }
        }
    }
    if started {
        words.push(word);
    }
    Ok(words)
}

/// Parse a human-friendly duration such as `500ms`, `30s`, `2m` or `1h`.
/// A bare number is interpreted as seconds.
pub fn parse_duration(raw: &str) -> Result<Duration> {
    let s = raw.trim();
    let invalid = || {
        Error::Config(format!(
            "Invalid duration '{}'. Expected e.g. '500ms', '30s', '2m' or '1h'",
            raw
        ))
    };
    if s.is_empty() {
        return Err(invalid());
    }
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(s.len());
    let (num, unit) = s.split_at(split);
    let value: f64 = num.parse().map_err(|_| invalid())?;
    if !value.is_finite() || value < 0.0 {
        return Err(invalid());
    }
    let seconds = match unit.trim() {
        "ms" => value / 1000.0,
        "" | "s" => value,
        "m" => value * 60.0,
        "h" => value * 3600.0,
        _ => return Err(invalid()),
    };
    // Absurdly large values overflow `Duration`; report them instead of panicking.
    Duration::try_from_secs_f64(seconds).map_err(|_| invalid())
}

/// Edit distance between two strings: insertions, deletions, substitutions
/// and swaps of adjacent characters each cost one.
fn edit_distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (i, row) in rows.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut best = (rows[i - 1][j - 1] + cost)
                .min(rows[i - 1][j] + 1)
                .min(rows[i][j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// A GitHub Actions workflow command that shows `message` as an error
/// annotation, with `%`, CR and LF escaped as the runner expects.
pub fn github_error(title: &str, message: &str) -> String {
    github_error_at(title, message, None)
}

/// True when `value` counts as set: not empty, `0` or `false`.
pub fn is_truthy(value: &str) -> bool {
    !(value.is_empty() || value == "0" || value.eq_ignore_ascii_case("false"))
}

/// True when running in GitHub Actions.
pub fn github_actions() -> bool {
    std::env::var("GITHUB_ACTIONS").is_ok_and(|v| v == "true")
}

/// Whether to color output that is not going to a terminal: GitHub Actions
/// logs render ANSI colors, unless `NO_COLOR` or `CLICOLOR=0` says otherwise.
pub fn force_color(github: bool, no_color: Option<&str>, clicolor: Option<&str>) -> bool {
    github && no_color.is_none_or(str::is_empty) && clicolor != Some("0")
}

/// [`github_error`], pointing at `file:line` when `at` is given so the
/// annotation shows up on that line of the task file.
pub fn github_error_at(title: &str, message: &str, at: Option<&str>) -> String {
    github_annotation("error", title, message, at)
}

/// A GitHub Actions annotation of `level` (`error`, `warning`, `notice`).
pub fn github_annotation(level: &str, title: &str, message: &str, at: Option<&str>) -> String {
    let escape = |text: &str, property: bool| {
        let mut out = String::with_capacity(text.len());
        for c in text.chars() {
            match c {
                '%' => out.push_str("%25"),
                '\r' => out.push_str("%0D"),
                '\n' => out.push_str("%0A"),
                ':' if property => out.push_str("%3A"),
                ',' if property => out.push_str("%2C"),
                c => out.push(c),
            }
        }
        out
    };
    let place = at
        .and_then(|at| at.rsplit_once(':'))
        .filter(|(_, line)| line.parse::<usize>().is_ok())
        .map_or(String::new(), |(file, line)| {
            format!("file={},line={},", escape(file, true), line)
        });
    format!(
        "::{} {}title={}::{}",
        level,
        place,
        escape(title, true),
        escape(message, false)
    )
}

/// Longest word, in characters, that [`closest`] looks for. Comparing takes
/// time and memory in proportion to the product of the lengths.
const MAX_TYPO_LEN: usize = 200;

/// The candidate most like `word`, when it is close enough to be a typo.
pub fn closest<'a>(word: &str, candidates: impl IntoIterator<Item = &'a str>) -> Option<&'a str> {
    let word = word.to_lowercase();
    let len = word.chars().count();
    if len > MAX_TYPO_LEN {
        return None;
    }
    let limit = (len / 3).clamp(1, 3);
    candidates
        .into_iter()
        // The distance is at least the difference in length.
        .filter(|c| c.to_lowercase().chars().count().abs_diff(len) <= limit)
        .map(|c| (edit_distance(&word, &c.to_lowercase()), c))
        .filter(|(d, c)| *d > 0 && *d <= limit && c.to_lowercase() != word)
        .min_by_key(|(d, _)| *d)
        .map(|(_, c)| c)
}

/// Parse the contents of a `.env` file into `KEY=VALUE` pairs.
///
/// Supports `KEY=value`, an optional `export ` prefix, `#` comments (whole
/// lines, and after an unquoted value), single-quoted values (literal) and
/// double-quoted values (with `\n`, `\t`, `\"` and `\\` escapes). There is no
/// variable expansion. Errors name the offending line number.
pub fn parse_dotenv(content: &str) -> std::result::Result<Vec<(String, String)>, String> {
    let mut vars = Vec::new();
    for (n, raw) in content.lines().enumerate() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let line = line
            .strip_prefix("export ")
            .map(str::trim_start)
            .unwrap_or(line);
        let (key, value) = line
            .split_once('=')
            .ok_or_else(|| format!("line {}: expected KEY=VALUE", n + 1))?;
        let key = key.trim();
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.')
        {
            return Err(format!("line {}: invalid variable name '{}'", n + 1, key));
        }
        let value = value.trim();
        let parsed = if let Some(rest) = value.strip_prefix('"') {
            let mut out = String::new();
            let mut chars = rest.chars();
            let mut closed = false;
            while let Some(c) = chars.next() {
                match c {
                    '"' => {
                        closed = true;
                        break;
                    }
                    '\\' => match chars.next() {
                        Some('n') => out.push('\n'),
                        Some('t') => out.push('\t'),
                        Some('r') => out.push('\r'),
                        Some(other) => out.push(other),
                        None => out.push('\\'),
                    },
                    other => out.push(other),
                }
            }
            if !closed {
                return Err(format!("line {}: unterminated quote", n + 1));
            }
            out
        } else if let Some(rest) = value.strip_prefix('\'') {
            rest.split_once('\'')
                .map(|(inner, _)| inner.to_string())
                .ok_or_else(|| format!("line {}: unterminated quote", n + 1))?
        } else {
            // An unquoted value ends at whitespace followed by `#`.
            let end = value
                .char_indices()
                .find(|&(i, c)| c == '#' && value[..i].ends_with(char::is_whitespace))
                .map(|(i, _)| i)
                .unwrap_or(value.len());
            value[..end].trim_end().to_string()
        };
        vars.push((key.to_string(), parsed));
    }
    Ok(vars)
}

/// 64-bit FNV-1a hash. Unlike `DefaultHasher` its output is stable across
/// Rust releases, which matters for fingerprints persisted on disk.
#[derive(Debug, Clone)]
pub struct Fnv(u64);

impl Default for Fnv {
    fn default() -> Self {
        Fnv(0xcbf29ce484222325)
    }
}

impl Fnv {
    pub fn write(&mut self, bytes: &[u8]) {
        for b in bytes {
            self.0 ^= *b as u64;
            self.0 = self.0.wrapping_mul(0x100000001b3);
        }
    }

    /// Write a length-prefixed field so adjacent fields cannot run together.
    pub fn field(&mut self, bytes: &[u8]) {
        self.write(&(bytes.len() as u64).to_le_bytes());
        self.write(bytes);
    }

    pub fn finish(&self) -> String {
        format!("{:016x}", self.0)
    }
}

impl std::io::Write for Fnv {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        Fnv::write(self, bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_dotenv_files() {
        let content = "# comment\n\nA=1\nexport B = two words # trailing\nC=\"x\\ny \\\"q\\\" # kept\"\nD='lit # eral $X'\nE=\nF=a#b\n";
        assert_eq!(
            parse_dotenv(content).unwrap(),
            vec![
                ("A".to_string(), "1".to_string()),
                ("B".to_string(), "two words".to_string()),
                ("C".to_string(), "x\ny \"q\" # kept".to_string()),
                ("D".to_string(), "lit # eral $X".to_string()),
                ("E".to_string(), String::new()),
                ("F".to_string(), "a#b".to_string()),
            ]
        );
    }

    #[test]
    fn rejects_malformed_dotenv_lines() {
        assert!(parse_dotenv("NOEQUALS").unwrap_err().contains("line 1"));
        assert!(parse_dotenv("A=1\n=x").unwrap_err().contains("line 2"));
        assert!(parse_dotenv("A B=1").unwrap_err().contains("invalid"));
        assert!(
            parse_dotenv("A=\"open")
                .unwrap_err()
                .contains("unterminated")
        );
        assert!(
            parse_dotenv("A='open")
                .unwrap_err()
                .contains("unterminated")
        );
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration("500ms").unwrap(), Duration::from_millis(500));
        assert_eq!(parse_duration("30s").unwrap(), Duration::from_secs(30));
        assert_eq!(parse_duration("2m").unwrap(), Duration::from_secs(120));
        assert_eq!(parse_duration("1h").unwrap(), Duration::from_secs(3600));
        assert_eq!(parse_duration("5").unwrap(), Duration::from_secs(5));
        assert_eq!(parse_duration("1.5s").unwrap(), Duration::from_millis(1500));
    }

    #[test]
    fn rejects_bad_durations() {
        assert!(parse_duration("").is_err());
        assert!(parse_duration("abc").is_err());
        assert!(parse_duration("10x").is_err());
        assert!(parse_duration("-1s").is_err());
    }

    #[test]
    fn fnv_is_deterministic() {
        let mut a = Fnv::default();
        a.field(b"hello");
        let mut b = Fnv::default();
        b.field(b"hello");
        assert_eq!(a.finish(), b.finish());
        let mut c = Fnv::default();
        c.field(b"hellp");
        assert_ne!(a.finish(), c.finish());
    }

    #[test]
    fn edit_distance_counts_single_character_edits() {
        assert_eq!(edit_distance("", ""), 0);
        assert_eq!(edit_distance("abc", "abc"), 0);
        assert_eq!(edit_distance("abc", ""), 3);
        assert_eq!(edit_distance("kitten", "sitting"), 3);
        assert_eq!(edit_distance("retires", "retries"), 1, "a swap is one edit");
        assert_eq!(edit_distance("dri", "dir"), 1);
        assert_eq!(edit_distance("日本", "日本語"), 1);
    }

    #[test]
    fn github_errors_can_point_at_a_line() {
        assert_eq!(
            github_error_at("t", "m", Some("docs/tasks.md:14")),
            "::error file=docs/tasks.md,line=14,title=t::m"
        );
        // Windows drive letters contain a colon of their own.
        assert_eq!(
            github_error_at("t", "m", Some(r"C:\p\tasks.md:7")),
            "::error file=C%3A\\p\\tasks.md,line=7,title=t::m"
        );
        // Anything that is not `file:line` is left out.
        assert_eq!(
            github_error_at("t", "m", Some("nonsense")),
            "::error title=t::m"
        );
        assert_eq!(github_error_at("t", "m", None), "::error title=t::m");
        assert!(force_color(true, None, None));
        assert!(force_color(true, Some(""), Some("1")));
        assert!(!force_color(false, None, None));
        assert!(!force_color(true, Some("1"), None));
        assert!(!force_color(true, None, Some("0")));
        assert_eq!(
            github_annotation("warning", "t", "m", Some("tasks.md:3")),
            "::warning file=tasks.md,line=3,title=t::m"
        );
    }

    #[test]
    fn github_errors_escape_the_message_and_the_title() {
        assert_eq!(
            github_error("mq-task", "100% failed\nsee log"),
            "::error title=mq-task::100%25 failed%0Asee log"
        );
        assert_eq!(github_error("a: b, c", "x"), "::error title=a%3A b%2C c::x");
    }

    #[test]
    fn suggests_only_close_matches() {
        let keys = ["retries", "timeout", "depends", "alias"];
        assert_eq!(closest("retires", keys), Some("retries"));
        assert_eq!(closest("timeuot", keys), Some("timeout"));
        assert_eq!(
            closest("DEPENDS", keys),
            None,
            "an exact match is not a typo"
        );
        assert_eq!(closest("depend", keys), Some("depends"));
        assert_eq!(closest("zzzzzz", keys), None);
        // Short words must be nearly identical.
        assert_eq!(closest("al", keys), None);
        assert_eq!(closest("alia", keys), Some("alias"));
        assert_eq!(closest("x", std::iter::empty()), None);
    }

    #[test]
    fn splits_plain_words() {
        for posix in [true, false] {
            assert_eq!(split_command_as("go run", posix).unwrap(), ["go", "run"]);
            assert_eq!(
                split_command_as("  python3   -u  ", posix).unwrap(),
                ["python3", "-u"]
            );
            assert!(split_command_as("   ", posix).unwrap().is_empty());
        }
    }

    #[test]
    fn double_quotes_group_words() {
        for posix in [true, false] {
            assert_eq!(
                split_command_as(r#""/opt/my tools/py" -u"#, posix).unwrap(),
                ["/opt/my tools/py", "-u"]
            );
            assert_eq!(
                split_command_as(r#"a "" b"#, posix).unwrap(),
                ["a", "", "b"]
            );
        }
    }

    #[test]
    fn windows_keeps_backslashes() {
        assert_eq!(
            split_command_as(r#""C:\Program Files\Python\python.exe" -u"#, false).unwrap(),
            [r"C:\Program Files\Python\python.exe", "-u"]
        );
        assert_eq!(
            split_command_as(r"C:\tools\go.exe run", false).unwrap(),
            [r"C:\tools\go.exe", "run"]
        );
        // Single quotes are ordinary characters there.
        assert_eq!(split_command_as("it's", false).unwrap(), ["it's"]);
    }

    #[test]
    fn posix_escapes_and_single_quotes() {
        assert_eq!(
            split_command_as(r"/opt/my\ tools/py -u", true).unwrap(),
            ["/opt/my tools/py", "-u"]
        );
        assert_eq!(
            split_command_as("'a b' \"c\\\"d\"", true).unwrap(),
            ["a b", "c\"d"]
        );
    }

    #[test]
    fn unterminated_quotes_are_errors() {
        for posix in [true, false] {
            assert!(split_command_as("\"abc", posix).is_err());
        }
        assert!(split_command_as("'abc", true).is_err());
    }

    #[test]
    fn very_long_words_are_not_compared() {
        let long = "a".repeat(1_000_000);
        let other = format!("{long}b");
        assert_eq!(closest(&long, [other.as_str()]), None);
        assert_eq!(
            closest("retires", [long.as_str(), "retries"]),
            Some("retries")
        );
    }

    /// Text dense in the characters the quoting rules care about.
    fn quoted_text() -> impl Strategy<Value = String> {
        prop_oneof![
            r#"[ab \t\n\r'"\\$`#=]{0,40}"#,
            prop::collection::vec(any::<char>(), 0..40).prop_map(String::from_iter),
        ]
    }

    proptest! {
        #[test]
        fn split_command_never_panics_or_grows(input in quoted_text(), posix in any::<bool>()) {
            if let Ok(words) = split_command_as(&input, posix) {
                prop_assert!(words.iter().map(String::len).sum::<usize>() <= input.len());
                prop_assert!(words.len() <= input.len());
            }
        }

        #[test]
        fn single_quoted_words_round_trip(words in prop::collection::vec("[^']{0,8}", 0..5)) {
            let line = words.iter().map(|w| format!("'{w}'")).collect::<Vec<_>>().join(" ");
            prop_assert_eq!(split_command_as(&line, true).unwrap(), words);
        }

        #[test]
        fn windows_paths_keep_their_backslashes(words in prop::collection::vec(r#"[a-z\\ ]{0,8}"#, 0..5)) {
            let line = words.iter().map(|w| format!("\"{w}\"")).collect::<Vec<_>>().join(" ");
            prop_assert_eq!(split_command_as(&line, false).unwrap(), words);
        }

        #[test]
        fn dotenv_never_panics_or_grows(input in quoted_text(), assign in any::<bool>()) {
            let content = if assign { format!("export K={input}") } else { input };
            if let Ok(vars) = parse_dotenv(&content) {
                let size: usize = vars.iter().map(|(k, v)| k.len() + v.len()).sum();
                prop_assert!(size <= content.len());
            }
        }

        #[test]
        fn dotenv_values_round_trip(value in quoted_text()) {
            let escaped = value
                .replace('\\', "\\\\")
                .replace('"', "\\\"")
                .replace('\n', "\\n")
                .replace('\r', "\\r");
            prop_assert_eq!(
                parse_dotenv(&format!("K=\"{escaped}\" # note")).unwrap(),
                vec![("K".to_string(), value)]
            );
        }
    }
}
