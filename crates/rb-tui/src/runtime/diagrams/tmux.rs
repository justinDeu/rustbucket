//! Read the attached client's identity from tmux, never the environment of
//! the first client to start its server. No escape query, stdin or set-option.
use std::process::Stdio;
use std::time::Duration;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Client {
    Ready(Option<(u16, u16)>),
    Blocked,
    Unsupported,
    Unavailable,
}

impl Client {
    pub(super) fn health(&self) -> &'static str {
        match self {
            Self::Ready(_) => "tmux · Kitty graphics passthrough enabled",
            Self::Blocked => {
                "tmux · passthrough off. Run tmux set -p allow-passthrough on and restart Rustbucket."
            }
            Self::Unsupported => "tmux · use Ghostty or Kitty for inline graphics",
            Self::Unavailable => "tmux · could not read client or passthrough settings",
        }
    }
}

pub(super) async fn detect(mode: &str) -> Client {
    let Ok(pane) = std::env::var("TMUX_PANE") else {
        return Client::Unavailable;
    };
    if !pane
        .strip_prefix('%')
        .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
    {
        return Client::Unavailable;
    }
    let mut command = tokio::process::Command::new("tmux");
    const FORMAT: &str = concat!(
        "#{pane_id}|#{allow-passthrough}|#{client_cell_width}|#{client_cell_height}|",
        "#{client_termname}|#{client_termtype}"
    );
    command
        .args(["display-message", "-p", "-t", &pane, FORMAT])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    // A stuck tmux server can only delay startup. Late output dies with
    // the private pipe and can never become input to the editor.
    match tokio::time::timeout(Duration::from_millis(400), command.output()).await {
        Ok(Ok(output)) if output.status.success() => {
            parse(&String::from_utf8_lossy(&output.stdout), &pane, mode)
        }
        _ => Client::Unavailable,
    }
}

fn parse(line: &str, pane: &str, mode: &str) -> Client {
    let fields = line.trim_end().splitn(6, '|').collect::<Vec<_>>();
    let [target, pass, width, height, term, kind] = fields.as_slice() else {
        return Client::Unavailable;
    };
    if *target != pane || pass.is_empty() {
        return Client::Unavailable;
    }
    let name = kind.split([' ', '(']).next().unwrap_or_default();
    let known = matches!(*term, "xterm-ghostty" | "xterm-kitty")
        || name.eq_ignore_ascii_case("ghostty")
        || name.eq_ignore_ascii_case("kitty");
    if !(mode == "kitty" || mode == "auto" && known) {
        return Client::Unsupported;
    }
    match *pass {
        "off" => Client::Blocked,
        "on" | "all" => Client::Ready(
            width
                .parse()
                .ok()
                .zip(height.parse().ok())
                .filter(super::valid_cell),
        ),
        _ => Client::Unavailable,
    }
}

// The library's tmux encoder puts the entire raw RGBA image in one
// control string. tmux drops that above input-buffer-size. Transmit PNG
// once, in separate passthrough packets, and let tmux repaint ordinary
// Unicode placeholder cells when a pane moves or is covered.
use base64::{Engine, engine::general_purpose::STANDARD};
use ratatui::{buffer::Buffer, layout::Rect, widgets::Widget};
use std::{fmt::Write, sync::Mutex};

pub(super) struct Picture {
    color: String,
    transfer: Mutex<String>,
}

impl Picture {
    pub(super) fn new(pixels: image::DynamicImage, area: Rect) -> image::ImageResult<Self> {
        let mut png = std::io::Cursor::new(Vec::new());
        pixels.write_to(&mut png, image::ImageFormat::Png)?;
        let id = ((uuid::Uuid::new_v4().as_u128() as u32) & 0xffffff).max(1);
        let [_, r, g, b] = id.to_be_bytes();
        Ok(Self {
            // This RGB value is an image ID even with NO_COLOR set.
            color: format!("\x1b[s\x1b[38;2;{r};{g};{b}m"),
            transfer: Mutex::new(encode(png.get_ref(), area, id)),
        })
    }
}

fn encode(png: &[u8], area: Rect, id: u32) -> String {
    let mut output = String::new();
    let mut parts = png.chunks(3072).peekable();
    let mut first = true;
    while let Some(bytes) = parts.next() {
        // q=2 suppresses both positive and negative replies on stdin.
        output.push_str("\x1bPtmux;\x1b\x1b_Gq=2,");
        if first {
            write!(
                output,
                "i={id},a=T,U=1,f=100,c={},r={},",
                area.width, area.height
            )
            .unwrap();
            first = false;
        }
        output.push_str(if parts.peek().is_some() {
            "m=1;"
        } else {
            "m=0;"
        });
        STANDARD.encode_string(bytes, &mut output);
        output.push_str("\x1b\x1b\\\x1b\\");
    }
    output
}

impl Widget for &Picture {
    fn render(self, area: Rect, buf: &mut Buffer) {
        let mut row = std::mem::take(&mut *self.transfer.lock().unwrap());
        for (y, mark) in area.rows().zip(MARKS) {
            // Each line carries its own row and starts at column zero.
            // Remaining cells inherit incrementing columns. Keep the run
            // together so ratatui never emits a partial row out of context.
            row.push_str(&self.color);
            row.push('\u{10eeee}');
            row.push(char::from_u32(mark).unwrap());
            row.push('\u{305}');
            for x in y.left() + 1..y.right() {
                row.push('\u{10eeee}');
                buf[(x, y.top())].set_skip(true);
            }
            row.push_str("\x1b[u");
            buf[(y.left(), y.top())].set_symbol(&row);
            row.clear();
        }
    }
}

// Row/column diacritic table from the Kitty graphics protocol.
// https://sw.kovidgoyal.net/kitty/graphics-protocol/#unicode-placeholders
const MARKS: [u32; 297] = [
    0x305, 0x30d, 0x30e, 0x310, 0x312, 0x33d, 0x33e, 0x33f, 0x346, 0x34a, 0x34b, 0x34c, 0x350,
    0x351, 0x352, 0x357, 0x35b, 0x363, 0x364, 0x365, 0x366, 0x367, 0x368, 0x369, 0x36a, 0x36b,
    0x36c, 0x36d, 0x36e, 0x36f, 0x483, 0x484, 0x485, 0x486, 0x487, 0x592, 0x593, 0x594, 0x595,
    0x597, 0x598, 0x599, 0x59c, 0x59d, 0x59e, 0x59f, 0x5a0, 0x5a1, 0x5a8, 0x5a9, 0x5ab, 0x5ac,
    0x5af, 0x5c4, 0x610, 0x611, 0x612, 0x613, 0x614, 0x615, 0x616, 0x617, 0x657, 0x658, 0x659,
    0x65a, 0x65b, 0x65d, 0x65e, 0x6d6, 0x6d7, 0x6d8, 0x6d9, 0x6da, 0x6db, 0x6dc, 0x6df, 0x6e0,
    0x6e1, 0x6e2, 0x6e4, 0x6e7, 0x6e8, 0x6eb, 0x6ec, 0x730, 0x732, 0x733, 0x735, 0x736, 0x73a,
    0x73d, 0x73f, 0x740, 0x741, 0x743, 0x745, 0x747, 0x749, 0x74a, 0x7eb, 0x7ec, 0x7ed, 0x7ee,
    0x7ef, 0x7f0, 0x7f1, 0x7f3, 0x816, 0x817, 0x818, 0x819, 0x81b, 0x81c, 0x81d, 0x81e, 0x81f,
    0x820, 0x821, 0x822, 0x823, 0x825, 0x826, 0x827, 0x829, 0x82a, 0x82b, 0x82c, 0x82d, 0x951,
    0x953, 0x954, 0xf82, 0xf83, 0xf86, 0xf87, 0x135d, 0x135e, 0x135f, 0x17dd, 0x193a, 0x1a17,
    0x1a75, 0x1a76, 0x1a77, 0x1a78, 0x1a79, 0x1a7a, 0x1a7b, 0x1a7c, 0x1b6b, 0x1b6d, 0x1b6e, 0x1b6f,
    0x1b70, 0x1b71, 0x1b72, 0x1b73, 0x1cd0, 0x1cd1, 0x1cd2, 0x1cda, 0x1cdb, 0x1ce0, 0x1dc0, 0x1dc1,
    0x1dc3, 0x1dc4, 0x1dc5, 0x1dc6, 0x1dc7, 0x1dc8, 0x1dc9, 0x1dcb, 0x1dcc, 0x1dd1, 0x1dd2, 0x1dd3,
    0x1dd4, 0x1dd5, 0x1dd6, 0x1dd7, 0x1dd8, 0x1dd9, 0x1dda, 0x1ddb, 0x1ddc, 0x1ddd, 0x1dde, 0x1ddf,
    0x1de0, 0x1de1, 0x1de2, 0x1de3, 0x1de4, 0x1de5, 0x1de6, 0x1dfe, 0x20d0, 0x20d1, 0x20d4, 0x20d5,
    0x20d6, 0x20d7, 0x20db, 0x20dc, 0x20e1, 0x20e7, 0x20e9, 0x20f0, 0x2cef, 0x2cf0, 0x2cf1, 0x2de0,
    0x2de1, 0x2de2, 0x2de3, 0x2de4, 0x2de5, 0x2de6, 0x2de7, 0x2de8, 0x2de9, 0x2dea, 0x2deb, 0x2dec,
    0x2ded, 0x2dee, 0x2def, 0x2df0, 0x2df1, 0x2df2, 0x2df3, 0x2df4, 0x2df5, 0x2df6, 0x2df7, 0x2df8,
    0x2df9, 0x2dfa, 0x2dfb, 0x2dfc, 0x2dfd, 0x2dfe, 0x2dff, 0xa66f, 0xa67c, 0xa67d, 0xa6f0, 0xa6f1,
    0xa8e0, 0xa8e1, 0xa8e2, 0xa8e3, 0xa8e4, 0xa8e5, 0xa8e6, 0xa8e7, 0xa8e8, 0xa8e9, 0xa8ea, 0xa8eb,
    0xa8ec, 0xa8ed, 0xa8ee, 0xa8ef, 0xa8f0, 0xa8f1, 0xaab0, 0xaab2, 0xaab3, 0xaab7, 0xaab8, 0xaabe,
    0xaabf, 0xaac1, 0xfe20, 0xfe21, 0xfe22, 0xfe23, 0xfe24, 0xfe25, 0xfe26, 0x10a0f, 0x10a38,
    0x1d185, 0x1d186, 0x1d187, 0x1d188, 0x1d189, 0x1d1aa, 0x1d1ab, 0x1d1ac, 0x1d1ad, 0x1d242,
    0x1d243, 0x1d244,
];

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn chunks_are_quiet_and_independently_wrapped() {
        let data = encode(&[0; 6145], Rect::new(0, 0, 12, 6), 123);
        let packets: Vec<_> = data.split("\x1bPtmux;").skip(1).collect();
        assert_eq!(packets.len(), 3);
        assert!(packets[0].contains("i=123,a=T,U=1,f=100,c=12,r=6,m=1;"));
        assert!(packets[1].contains("m=1;"));
        assert!(packets[2].contains("m=0;"));
        for packet in packets {
            assert!(packet.len() < 4200);
            assert!(packet.starts_with("\x1b\x1b_Gq=2,"));
            assert!(packet.ends_with("\x1b\x1b\\\x1b\\"));
        }
    }

    #[test]
    fn reads_the_target_pane_and_respects_explicit_modes() {
        use Client::*;
        for (line, mode, expected) in [
            (
                "%5|on|10|19|xterm-ghostty|ghostty 1.3",
                "auto",
                Ready(Some((10, 19))),
            ),
            ("%5|off|10|19|xterm-ghostty|", "auto", Blocked),
            ("%5|all|0|0|xterm-kitty|", "auto", Ready(None)),
            ("%5|on|||xterm-256color|kitty(0.49.2)", "auto", Ready(None)),
            ("%5|on|||xterm-256color|", "auto", Unsupported),
            ("%5|on|||xterm-256color|", "kitty", Ready(None)),
            ("%5|off|||xterm-256color|", "kitty", Blocked),
            ("%5|on|||xterm-kitty|", "sixel", Unsupported),
            ("%6|on|||xterm-kitty|", "auto", Unavailable),
            ("%5||||xterm-kitty|", "auto", Unavailable),
            ("", "auto", Unavailable),
        ] {
            assert_eq!(parse(line, "%5", mode), expected, "{line}");
        }
    }
}
