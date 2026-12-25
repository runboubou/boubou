//! The captions of a linked conversation, as plain lines on the standard streams.
use std::io::{self, Write};

/// `text` on one line without control characters. Names and text from a game or the model
/// could otherwise carry terminal commands, or fake a line of their own.
pub(crate) fn plain(text: &str) -> String {
    text.replace(char::is_control, " ")
}

/// The same for text that may break into lines, which then end with `end`.
fn plain_lines(text: &str, end: &str) -> String {
    let lines: Vec<_> = text.replace("\r\n", "\n").split('\n').map(plain).collect();
    lines.join(end)
}

#[derive(Default)]
pub(crate) struct Panel {
    reply_open: bool,
}

impl Panel {
    /// What the speech recogniser heard.
    pub(crate) fn heard(&mut self, text: &str) {
        if std::mem::take(&mut self.reply_open) {
            print!("\r\n");
        }
        print!("You: {}\r\n", plain(text));
        let _ = io::stdout().flush();
    }

    /// Streamed reply text from `who`.
    pub(crate) fn reply(&mut self, who: &str, text: &str) {
        if !std::mem::replace(&mut self.reply_open, true) {
            eprint!("{}: ", plain(who));
        }
        print!("{}", plain_lines(text, "\r\n"));
        let _ = io::stdout().flush();
    }

    /// The reply finished.
    pub(crate) fn reply_done(&mut self) {
        self.reply_open = false;
        print!("\r\n");
        let _ = io::stdout().flush();
    }

    /// Closes an open reply line, if any.
    pub(crate) fn reply_close(&mut self) {
        if self.reply_open {
            self.reply_done();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printed_text_carries_no_control_characters_or_faked_lines() {
        assert_eq!(
            plain("Sky\x1b[2Jrim\r\nYou: \u{9b}2Jno\x07"),
            "Sky [2Jrim  You:  2Jno "
        );
        let reply = "Hi\x1b]0;x\x07 there.\r\nOne\ttwo\n";
        assert_eq!(plain_lines(reply, "\n"), "Hi ]0;x  there.\nOne two\n");
        assert_eq!(plain_lines(reply, "\r\n"), "Hi ]0;x  there.\r\nOne two\r\n");
    }
}
