use vte::{Params, Parser, Perform};

const ESCAPE: &str = "\x1b";
const PASSED_CONTROLS: [u8; 4] = [b'\n', b'\r', b'\t', 0x08];
const CURSOR_AND_SCREEN: &str = "ABCDEFGHIJKLMPSTXZ@`abdefmrsu";
const CURSOR_POSITION_REPORT: u16 = 6;
const ALTERNATE_SCREENS: [u16; 3] = [47, 1047, 1049];
const HIDDEN_CURSOR: u16 = 25;
const BRACKETED_PASTE: u16 = 2004;
const CURSOR_KEYS: u16 = 1;
const ORIGIN: u16 = 6;
const AUTOWRAP: u16 = 7;
const SYNCHRONIZED_OUTPUT: u16 = 2026;
const SCREEN_MODES: [u16; 11] = [1, 6, 7, 12, 25, 47, 1047, 1048, 1049, 2004, 2026];

#[derive(Default)]
struct Modes {
    alternate: bool,
    hidden_cursor: bool,
    bracketed_paste: bool,
    cursor_keys: bool,
    keypad: bool,
    origin: bool,
    no_autowrap: bool,
    synchronized: bool,
    margins: bool,
    line_drawing: bool,
    cursor_shape: bool,
}

#[derive(Default)]
struct Passed {
    out: String,
    modes: Modes,
    answered: bool,
}

/// What the agent writes to its terminal, keeping only text, cursor, colour and screen sequences:
/// no title, clipboard, link, query of the terminal beyond the cursor's place and its kind,
/// mouse, device control or other string. Queries pass only when `answered`, since the terminal
/// answers on the agent's keys.
pub struct Filter {
    parser: Parser,
    passed: Passed,
}

impl Filter {
    pub fn new(answered: bool) -> Self {
        Self {
            parser: Parser::new(),
            passed: Passed {
                answered,
                ..Passed::default()
            },
        }
    }

    pub fn pass(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.parser.advance(&mut self.passed, bytes);
        std::mem::take(&mut self.passed.out).into_bytes()
    }

    /// What undoes the modes the agent left on, for when it has ended.
    pub fn finish(&self) -> Vec<u8> {
        let modes = &self.passed.modes;
        let mut out = format!("{ESCAPE}[0m");
        let mut reset = |on: bool, sequence: &str| {
            if on {
                out.push_str(ESCAPE);
                out.push_str(sequence);
            }
        };
        reset(modes.bracketed_paste, "[?2004l");
        reset(modes.cursor_keys, "[?1l");
        reset(modes.keypad, ">");
        reset(modes.synchronized, "[?2026l");
        reset(modes.alternate, "[?1049l");
        reset(modes.origin, "[?6l");
        reset(modes.margins, "7\x1b[r\x1b8");
        reset(modes.no_autowrap, "[?7h");
        reset(modes.line_drawing, "(B");
        reset(modes.hidden_cursor, "[?25h");
        reset(modes.cursor_shape, "[0 q");
        out.into_bytes()
    }
}

fn written(params: &Params) -> String {
    let mut out = String::new();
    for (index, param) in params.iter().enumerate() {
        if index > 0 {
            out.push(';');
        }
        for (place, value) in param.iter().enumerate() {
            if place > 0 {
                out.push(':');
            }
            out.push_str(&value.to_string());
        }
    }
    out
}

fn only(params: &Params, value: u16) -> bool {
    params.iter().all(|param| param == [value]) && !params.is_empty()
}

impl Passed {
    fn csi_passes(&mut self, params: &Params, intermediates: &[u8], action: char) -> bool {
        match (intermediates, action) {
            ([], 'n') => self.answered && only(params, CURSOR_POSITION_REPORT),
            ([], 'c') => self.answered && params.iter().all(|param| param == [0]),
            ([], 'r') => {
                self.modes.margins = true;
                true
            }
            ([], action) => CURSOR_AND_SCREEN.contains(action),
            ([b' '], 'q') => {
                self.modes.cursor_shape = true;
                true
            }
            ([b'?'], 'h' | 'l') => {
                let modes: Vec<u16> = params
                    .iter()
                    .filter_map(|param| (param.len() == 1).then_some(param[0]))
                    .collect();
                if modes.len() != params.len() || modes.is_empty() {
                    return false;
                }
                if !modes.iter().all(|mode| SCREEN_MODES.contains(mode)) {
                    return false;
                }
                let on = action == 'h';
                for mode in modes {
                    match mode {
                        mode if ALTERNATE_SCREENS.contains(&mode) => self.modes.alternate = on,
                        HIDDEN_CURSOR => self.modes.hidden_cursor = !on,
                        BRACKETED_PASTE => self.modes.bracketed_paste = on,
                        CURSOR_KEYS => self.modes.cursor_keys = on,
                        ORIGIN => self.modes.origin = on,
                        AUTOWRAP => self.modes.no_autowrap = !on,
                        SYNCHRONIZED_OUTPUT => self.modes.synchronized = on,
                        _ => {}
                    }
                }
                true
            }
            _ => false,
        }
    }
}

impl Perform for Passed {
    fn print(&mut self, character: char) {
        if !('\u{80}'..='\u{9f}').contains(&character) {
            self.out.push(character);
        }
    }

    fn execute(&mut self, byte: u8) {
        if PASSED_CONTROLS.contains(&byte) {
            self.out.push(char::from(byte));
        }
    }

    fn csi_dispatch(&mut self, params: &Params, intermediates: &[u8], ignore: bool, action: char) {
        if ignore || !self.csi_passes(params, intermediates, action) {
            return;
        }
        let (marker, rest) = match intermediates {
            [marker @ b'<'..=b'?', rest @ ..] => (Some(char::from(*marker)), rest),
            rest => (None, rest),
        };
        self.out.push_str(ESCAPE);
        self.out.push('[');
        self.out.extend(marker);
        self.out.push_str(&written(params));
        self.out.extend(rest.iter().map(|byte| char::from(*byte)));
        self.out.push(action);
    }

    fn esc_dispatch(&mut self, intermediates: &[u8], ignore: bool, byte: u8) {
        let passes = match (intermediates, byte) {
            ([], b'7' | b'8' | b'D' | b'E' | b'H' | b'M' | b'c') => true,
            ([], b'=') => {
                self.modes.keypad = true;
                true
            }
            ([], b'>') => {
                self.modes.keypad = false;
                true
            }
            ([b'('], b'0') => {
                self.modes.line_drawing = true;
                true
            }
            ([b'('], b'B') => {
                self.modes.line_drawing = false;
                true
            }
            ([b')'], b'B' | b'0') => true,
            _ => false,
        };
        if ignore || !passes {
            return;
        }
        self.out.push_str(ESCAPE);
        self.out.extend(
            intermediates
                .iter()
                .map(|intermediate| char::from(*intermediate)),
        );
        self.out.push(char::from(byte));
    }
}

#[cfg(test)]
mod tests {
    use super::Filter;

    #[test]
    fn only_text_cursor_colour_and_screen_reach_the_terminal() {
        let mut filter = Filter::new(true);
        let written = concat!(
            "\x1b[?1049h\x1b[?25l\x1b[2J\x1b[1;1Hplain \x1b[38:2::255:0:0mred\x1b[0m\r\n",
            "\x1b]52;c;c2VjcmV0\x07",
            "\x1b]8;;https://example.org\x1b\\link\x1b]8;;\x1b\\",
            "\x1b]0;title\x07\x1bP+q544e\x1b\\\x1b_apc\x1b\\",
            "\x1b[?1000h\x1b[?25;1000h\x1b[21t\x1b[>c\x1b[5n\x1b[>1u",
            "\u{9b}31m\x1b[6n\x1b[2 q\x1b(0q\x1b(B\x07end",
        );
        let (first, second) = written.as_bytes().split_at(30);
        let mut out = filter.pass(first);
        out.extend(filter.pass(second));
        assert_eq!(
            String::from_utf8_lossy(&out),
            concat!(
                "\x1b[?1049h\x1b[?25l\x1b[2J\x1b[1;1Hplain \x1b[38:2:0:255:0:0mred\x1b[0m\r\n",
                "link31m\x1b[6n\x1b[2 q\x1b(0q\x1b(Bend",
            )
        );
        assert_eq!(
            String::from_utf8_lossy(&filter.finish()),
            "\x1b[0m\x1b[?1049l\x1b[?25h\x1b[0 q"
        );
    }

    #[test]
    fn queries_pass_only_when_the_agent_hears_the_answer() {
        let mut filter = Filter::new(false);
        assert_eq!(
            String::from_utf8_lossy(&filter.pass(b"\x1b[6n\x1b[c\x1b[1;20r\x1b(0q")),
            "\x1b[1;20r\x1b(0q"
        );
        assert_eq!(
            String::from_utf8_lossy(&filter.finish()),
            "\x1b[0m\x1b7\x1b[r\x1b8\x1b(B"
        );
    }
}
