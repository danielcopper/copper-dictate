use std::path::{Path, PathBuf};

/// KDE's global shortcut service names the shortcuts' component after this file.
const DESKTOP_ENTRY: &str = "copper-dictate.desktop";
pub(crate) const DESKTOP_ENTRY_NAME: &str = DESKTOP_ENTRY
    .split_at(DESKTOP_ENTRY.len() - ".desktop".len())
    .0;

pub(crate) const TOGGLE_SHORTCUT: &str = "Meta+H";
pub(crate) const CANCEL_SHORTCUT: &str = "Meta+Shift+H";

pub(crate) fn desktop_entry_path(data_home: &Path) -> PathBuf {
    data_home.join("applications").join(DESKTOP_ENTRY)
}

struct Action {
    id: &'static str,
    name: &'static str,
    arguments: &'static str,
    shortcut: &'static str,
}

const TOGGLE: Action = Action {
    id: "toggle",
    name: "Start or stop a dictation",
    arguments: "toggle --no-print",
    shortcut: TOGGLE_SHORTCUT,
};

const CANCEL: Action = Action {
    id: "cancel",
    name: "Cancel the dictation",
    arguments: "cancel",
    shortcut: CANCEL_SHORTCUT,
};

const ACTIONS: [&Action; 2] = [&TOGGLE, &CANCEL];

fn exec_line(program: &str, action: &Action) -> String {
    format!("Exec={program} {}", action.arguments)
}

/// The desktop entry whose actions KDE's global shortcut service binds to the shortcuts; the
/// service type keeps it from adding a shortcut that launches the entry itself.
pub(crate) fn desktop_entry(binary: &str) -> String {
    let program = exec_word(binary);
    let ids = ACTIONS.map(|action| action.id).join(";");
    let sections = ACTIONS
        .iter()
        .map(|action| {
            format!(
                "
[Desktop Action {}]
Name={}
{}
X-KDE-Shortcuts={}
",
                action.id,
                action.name,
                exec_line(&program, action),
                action.shortcut,
            )
        })
        .collect::<Vec<_>>()
        .concat();
    format!(
        "[Desktop Entry]
Type=Application
Name=copper-dictate
Comment=Live dictation
{}
NoDisplay=true
X-KDE-GlobalShortcutType=Service
Actions={ids};
{}",
        exec_line(&program, &TOGGLE),
        sections,
    )
}

pub(crate) fn runs(entry: &str, binary: &str) -> bool {
    let program = exec_word(binary);
    ACTIONS.iter().all(|action| {
        let exec = exec_line(&program, action);
        entry.lines().any(|line| line == exec)
    })
}

/// One word of an `Exec` key as the Desktop Entry Specification quotes it: in double quotes
/// when it holds a reserved character, and with the string escape of the backslash on top.
fn exec_word(word: &str) -> String {
    const RESERVED: [char; 19] = [
        ' ', '\t', '\n', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(',
        ')', '`',
    ];
    let word = word.replace('%', "%%");
    if !word.contains(RESERVED) {
        return word;
    }
    let mut quoted = String::from("\"");
    for char in word.chars() {
        if matches!(char, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(char);
    }
    quoted.push('"');
    quoted.replace('\\', "\\\\")
}

#[cfg(test)]
mod tests {
    use super::exec_word;

    #[test]
    fn a_word_without_reserved_characters_stays_bare() {
        assert_eq!(
            exec_word("/home/me/.local/bin/copper-dictate"),
            "/home/me/.local/bin/copper-dictate"
        );
    }

    #[test]
    fn a_word_with_reserved_characters_is_quoted_and_escaped_twice() {
        assert_eq!(exec_word("/opt/my apps/cd"), r#""/opt/my apps/cd""#);
        assert_eq!(exec_word(r#"/a"b`c$d\e"#), r#""/a\\"b\\`c\\$d\\\\e""#);
    }

    #[test]
    fn a_percent_sign_is_no_field_code() {
        assert_eq!(exec_word("/opt/100%/cd"), "/opt/100%%/cd");
    }
}
