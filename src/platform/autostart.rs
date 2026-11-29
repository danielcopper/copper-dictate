use std::path::{Path, PathBuf};
use std::time::Duration;

pub(crate) const UNIT: &str = "copper-dictate.service";

/// Long enough for systemd to have restarted a daemon that fails at its start, since the unit
/// keeps the default `RestartSec` of 100 ms.
pub(crate) const START_WAIT: Duration = Duration::from_secs(1);

pub(crate) fn unit_path(config_home: &Path) -> PathBuf {
    config_home.join("systemd").join("user").join(UNIT)
}

pub(crate) fn unit(binary: &str) -> String {
    let program = exec_word(binary);
    format!(
        "[Unit]
Description=copper-dictate, live dictation
PartOf=graphical-session.target
After=graphical-session.target

[Service]
Type=exec
ExecStart={program} daemon
Restart=on-failure

[Install]
WantedBy=graphical-session.target
"
    )
}

/// One word of `ExecStart` as systemd reads it: specifiers, variables, backslashes and quotes
/// escaped, and in double quotes unless it is plain.
fn exec_word(word: &str) -> String {
    let plain = |char: char| char.is_ascii_alphanumeric() || "/._+-".contains(char);
    if word.chars().all(plain) {
        return word.to_owned();
    }
    let mut quoted = String::from("\"");
    for char in word.chars() {
        match char {
            '%' => quoted.push_str("%%"),
            '$' => quoted.push_str("$$"),
            '\\' | '"' | '\'' => {
                quoted.push('\\');
                quoted.push(char);
            }
            char => quoted.push(char),
        }
    }
    quoted.push('"');
    quoted
}

#[cfg(test)]
mod tests {
    use super::exec_word;

    #[test]
    fn a_plain_word_stays_bare() {
        assert_eq!(
            exec_word("/home/me/.local/bin/copper-dictate"),
            "/home/me/.local/bin/copper-dictate"
        );
    }

    #[test]
    fn any_other_word_is_quoted_with_specifiers_variables_and_quotes_escaped() {
        assert_eq!(exec_word("/opt/my apps/cd"), r#""/opt/my apps/cd""#);
        assert_eq!(exec_word(r#"/a%b$c\d"e'f"#), r#""/a%%b$$c\\d\"e\'f""#);
    }
}
