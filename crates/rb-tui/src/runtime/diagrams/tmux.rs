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

#[cfg(test)]
mod tests {
    use super::*;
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
