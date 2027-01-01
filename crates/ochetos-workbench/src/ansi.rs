/// Standard 16-color ANSI foreground palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AnsiColor {
    Black,
    Red,
    Green,
    Yellow,
    Blue,
    Magenta,
    Cyan,
    White,
    BrightBlack,
    BrightRed,
    BrightGreen,
    BrightYellow,
    BrightBlue,
    BrightMagenta,
    BrightCyan,
    BrightWhite,
}

/// Text styling attributes decoded from ANSI SGR escape sequences.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct AnsiStyle {
    pub foreground: Option<AnsiColor>,
    pub bold: bool,
    pub dim: bool,
}

impl AnsiStyle {
    /// Unstyled default text appearance.
    pub const PLAIN: Self = Self {
        foreground: None,
        bold: false,
        dim: false,
    };

    /// Whether all styling attributes are at their default values.
    #[must_use]
    pub fn is_plain(self) -> bool {
        self == Self::PLAIN
    }
}

/// A contiguous UTF-8 byte span of a console line sharing one [`AnsiStyle`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AnsiStyleRun {
    pub utf8_length: usize,
    pub style: AnsiStyle,
}

/// A parsed chunk of plain text paired with its active [`AnsiStyle`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AnsiSegment {
    pub text: String,
    pub style: AnsiStyle,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum ParserState {
    #[default]
    Text,
    Escape,
    Intermediate,
    Csi(String),
    DiscardCsi,
    ControlString {
        escape: bool,
    },
}

/// Incrementally strips CSI, OSC, DCS and other control strings and decodes ANSI SGR colors across streaming reads.
#[derive(Clone, Debug, Default)]
pub struct AnsiStreamParser {
    state: ParserState,
    current_style: AnsiStyle,
}

impl AnsiStreamParser {
    const MAX_CSI_LENGTH: usize = 64;

    const PALETTE: [AnsiColor; 16] = [
        AnsiColor::Black,
        AnsiColor::Red,
        AnsiColor::Green,
        AnsiColor::Yellow,
        AnsiColor::Blue,
        AnsiColor::Magenta,
        AnsiColor::Cyan,
        AnsiColor::White,
        AnsiColor::BrightBlack,
        AnsiColor::BrightRed,
        AnsiColor::BrightGreen,
        AnsiColor::BrightYellow,
        AnsiColor::BrightBlue,
        AnsiColor::BrightMagenta,
        AnsiColor::BrightCyan,
        AnsiColor::BrightWhite,
    ];

    /// Creates a fresh streaming ANSI parser.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Resets the parser's pending escape buffer and active style.
    pub fn reset(&mut self) {
        self.state = ParserState::Text;
        self.current_style = AnsiStyle::PLAIN;
    }

    /// Parses an incoming text chunk, buffering incomplete escape sequences for the next chunk.
    pub fn parse(&mut self, input: &str) -> Vec<AnsiSegment> {
        if input.is_empty() {
            return Vec::new();
        }
        if self.state == ParserState::Text
            && !input.contains([
                '\x1b', '\u{90}', '\u{98}', '\u{9b}', '\u{9c}', '\u{9d}', '\u{9e}', '\u{9f}',
            ])
        {
            return vec![AnsiSegment {
                text: input.to_string(),
                style: self.current_style,
            }];
        }
        let mut segments: Vec<AnsiSegment> = Vec::new();
        let mut current_text = String::new();

        for ch in input.chars() {
            let code = ch as u32;
            let state = std::mem::replace(&mut self.state, ParserState::Text);
            // CAN and SUB abort a pending control sequence, including a split string.
            if state != ParserState::Text && matches!(ch, '\x18' | '\x1a') {
                continue;
            }
            match state {
                ParserState::Text => match ch {
                    '\u{9c}' => {}
                    '\x1b' | '\u{90}' | '\u{98}' | '\u{9b}'..='\u{9f}' => {
                        Self::flush_text(&mut segments, &mut current_text, self.current_style);
                        self.state = match ch {
                            '\u{9b}' => ParserState::Csi(String::new()),
                            '\x1b' => ParserState::Escape,
                            _ => ParserState::ControlString { escape: false },
                        };
                    }
                    _ => current_text.push(ch),
                },
                ParserState::Escape if ch == '[' => self.state = ParserState::Csi(String::new()),
                ParserState::Escape if matches!(ch, ']' | 'P' | 'X' | '^' | '_') => {
                    self.state = ParserState::ControlString { escape: false }
                }
                ParserState::Escape | ParserState::Intermediate => match code {
                    0x1b => self.state = ParserState::Escape,
                    0x20..=0x2f => self.state = ParserState::Intermediate,
                    0x30..=0x7e => {}
                    _ => current_text.push(ch),
                },
                ParserState::ControlString { escape } => match ch {
                    '\x07' | '\u{9c}' => {}
                    '\\' if escape => {}
                    // Recover at a line boundary if a device never terminates its OSC.
                    '\r' | '\n' => current_text.push(ch),
                    _ => {
                        self.state = ParserState::ControlString {
                            escape: ch == '\x1b',
                        }
                    }
                },
                ParserState::DiscardCsi => match code {
                    0x20..=0x3f => self.state = ParserState::DiscardCsi,
                    0x40..=0x7e => {}
                    0x1b => self.state = ParserState::Escape,
                    _ => current_text.push(ch),
                },
                ParserState::Csi(mut buffer) => {
                    if (0x40..=0x7E).contains(&code) {
                        if ch == 'm' {
                            self.apply_sgr(&buffer);
                        }
                    } else if (0x20..=0x3F).contains(&code) {
                        if buffer.len() < Self::MAX_CSI_LENGTH {
                            buffer.push(ch);
                            self.state = ParserState::Csi(buffer);
                        } else {
                            self.state = ParserState::DiscardCsi;
                        }
                    } else if code == 0x1B {
                        self.state = ParserState::Escape;
                    } else {
                        current_text.push(ch);
                    }
                }
            }
        }

        Self::flush_text(&mut segments, &mut current_text, self.current_style);
        segments
    }

    fn flush_text(segments: &mut Vec<AnsiSegment>, current_text: &mut String, style: AnsiStyle) {
        if current_text.is_empty() {
            return;
        }
        if let Some(last) = segments.last_mut()
            && last.style == style
        {
            last.text.push_str(current_text);
        } else {
            segments.push(AnsiSegment {
                text: std::mem::take(current_text),
                style,
            });
        }
        current_text.clear();
    }

    fn apply_sgr(&mut self, raw: &str) {
        // Colon-separated subparameters are one SGR instruction. Never apply
        // individual RGB channels as independent intensity or palette changes.
        let mut codes = raw.split(';');
        while let Some(item) = codes.next() {
            if let Some(group) = item.strip_prefix("38:") {
                self.current_style.foreground = group
                    .strip_prefix("5:")
                    .and_then(|value| value.parse::<usize>().ok())
                    .and_then(|index| Self::PALETTE.get(index).copied());
                continue;
            }
            let code = if item.is_empty() {
                0
            } else if let Ok(n) = item.parse::<u8>() {
                n
            } else {
                continue;
            };
            match code {
                0 => self.current_style = AnsiStyle::PLAIN,
                1 => self.current_style.bold = true,
                2 => self.current_style.dim = true,
                22 => {
                    self.current_style.bold = false;
                    self.current_style.dim = false;
                }
                30..=37 => {
                    self.current_style.foreground = Some(Self::PALETTE[usize::from(code - 30)]);
                }
                39 => self.current_style.foreground = None,
                90..=97 => {
                    self.current_style.foreground = Some(Self::PALETTE[usize::from(code - 90 + 8)]);
                }
                // Consume the entire color group even for unsupported background,
                // underline and true colors. Components are never independent SGR codes.
                38 | 48 | 58 => {
                    let color = match codes.next().and_then(|mode| mode.parse::<u8>().ok()) {
                        Some(5) => {
                            let Some(index) = codes.next().and_then(|n| n.parse::<u8>().ok())
                            else {
                                continue;
                            };
                            Self::PALETTE.get(usize::from(index)).copied()
                        }
                        Some(2) => {
                            if codes.nth(2).is_none() {
                                break;
                            }
                            None
                        }
                        _ => continue,
                    };
                    if code == 38 {
                        self.current_style.foreground = color;
                    }
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_device_strings_and_cancelled_escapes_cannot_inject_diagnostics() {
        let mut parser = AnsiStreamParser::new();
        assert_eq!(parser.parse("\x1bPfake.c:1: error: bad\x1b"), []);
        let parts = parser.parse("\\\u{9f}hidden\u{9c}\x1b[31\x18ok\x1b]discard\x1anext");
        assert_eq!(
            parts,
            [AnsiSegment {
                text: "oknext".into(),
                style: AnsiStyle::PLAIN
            }]
        );
        let parts = parser.parse("\x1b[1;38:5:10mgreen\x1b[38:2::1:2:31mnormal");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].style.foreground, Some(AnsiColor::BrightGreen));
        assert_eq!(
            parts[1].style,
            AnsiStyle {
                bold: true,
                ..AnsiStyle::PLAIN
            }
        );
    }

    #[test]
    fn padded_color_modes_consume_their_channels_without_changing_intensity() {
        let parts = AnsiStreamParser::new().parse("\x1b[38;05;1mred\x1b[48;02;1;2;32m!");
        assert_eq!(
            parts,
            [AnsiSegment {
                text: "red!".into(),
                style: AnsiStyle {
                    foreground: Some(AnsiColor::Red),
                    ..AnsiStyle::PLAIN
                },
            }]
        );
    }

    #[test]
    fn extended_colors_do_not_turn_components_into_style_changes() {
        let mut parser = AnsiStreamParser::new();
        let parts =
            parser.parse("\x1b[31mred\x1b[38;5;211mplain\x1b[58;2;1;2;31m!\x1b[48;2;1;31m?");
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].style.foreground, Some(AnsiColor::Red));
        assert_eq!(parts[1].text, "plain!?");
        assert_eq!(parts[1].style, AnsiStyle::PLAIN);
    }

    #[test]
    fn split_charset_and_c1_hyperlinks_preserve_source_locations() {
        let mut parser = AnsiStreamParser::new();
        assert_eq!(parser.parse("\x1b("), []);
        assert_eq!(parser.parse("B\u{9d}8;;file:///tmp/file.c"), []);
        let parts = parser.parse("\u{9c}\u{9b}31mfile.c\u{9d}8;;\u{9c}:12");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].text, "file.c:12");
        assert_eq!(parts[0].style.foreground, Some(AnsiColor::Red));
    }

    #[test]
    fn split_hyperlinks_keep_the_label_and_malformed_sequences_recover() {
        let mut parser = AnsiStreamParser::new();
        assert_eq!(parser.parse("\x1b]8;;file:///tmp/main.c\x1b"), []);
        let parts = parser.parse("\\main.c\x1b]8;;\x07:7: error: bad");
        assert_eq!(parts.len(), 1);
        assert_eq!(parts[0].text, "main.c:7: error: bad");
        let malformed = format!("\x1b[{}mready\x1b]dangling\nnext", "3".repeat(256));
        assert_eq!(parser.parse(&malformed)[0].text, "ready\nnext");
    }

    #[test]
    fn parses_split_escape_and_merges_adjacent_plain_segments() {
        let mut parser = AnsiStreamParser::new();
        assert_eq!(
            parser.parse("ok \x1b[3"),
            vec![AnsiSegment {
                text: "ok ".into(),
                style: AnsiStyle::PLAIN,
            }]
        );
        assert_eq!(
            parser.parse("1;1merror\x1b[0m done"),
            vec![
                AnsiSegment {
                    text: "error".into(),
                    style: AnsiStyle {
                        foreground: Some(AnsiColor::Red),
                        bold: true,
                        dim: false,
                    },
                },
                AnsiSegment {
                    text: " done".into(),
                    style: AnsiStyle::PLAIN,
                },
            ]
        );
    }

    #[test]
    fn supports_256_color_and_bright_sgr_and_strips_non_sgr_csi() {
        let mut parser = AnsiStreamParser::new();
        let segments = parser.parse("\x1b[2K\x1b[38;5;10mhi\x1b[22m\x1b[39m!");
        assert_eq!(
            segments,
            vec![
                AnsiSegment {
                    text: "hi".into(),
                    style: AnsiStyle {
                        foreground: Some(AnsiColor::BrightGreen),
                        bold: false,
                        dim: false,
                    },
                },
                AnsiSegment {
                    text: "!".into(),
                    style: AnsiStyle::PLAIN,
                },
            ]
        );
    }
}
