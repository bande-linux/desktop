use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct Row {
    pub label: String,
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Deserialize)]
pub struct Description {
    pub agent: Option<String>,
    #[serde(default)]
    pub foreign: bool,
    pub summary: String,
    pub effects: Vec<String>,
    pub rows: Vec<Row>,
}

impl Description {
    pub fn is_critical(&self) -> bool {
        self.effects.iter().any(|effect| effect == "critical")
    }
}

fn hidden(character: char) -> bool {
    matches!(
        character,
        '\u{061C}'
            | '\u{00AD}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    ) || (character.is_control() && character != '\n')
}

pub fn visible(text: &str) -> String {
    shown(text, hidden)
}

pub fn visible_line(text: &str) -> String {
    shown(text, |character| character == '\n' || hidden(character))
}

fn shown(text: &str, hides: impl Fn(char) -> bool) -> String {
    let mut shown = String::with_capacity(text.len());
    for character in text.chars() {
        match hides(character) {
            true => shown.push_str(&format!("⟨U+{:04X}⟩", u32::from(character))),
            false => shown.push(character),
        }
    }
    shown
}

#[cfg(test)]
mod tests {
    use super::visible;

    #[test]
    fn bidirectional_and_invisible_characters_are_shown_as_code_points() {
        assert_eq!(
            visible("invoice\u{202E}fdp.exe\u{200B}\tok\nnext"),
            "invoice⟨U+202E⟩fdp.exe⟨U+200B⟩⟨U+0009⟩ok\nnext"
        );
        assert_eq!(visible("Ünïcödé ✓ עברית"), "Ünïcödé ✓ עברית");
    }
}
