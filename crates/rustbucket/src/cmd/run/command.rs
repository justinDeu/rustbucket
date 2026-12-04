//! A prompt that starts with `/<name>` is a command of the daemon, not text
//! for the model: the run sends `RunCommand` with the origin `headless`, as
//! the TUI sends it for a line typed in the box.

use rb_ipc::{ClientRequest, ImageInput};

/// What the run sends for one prompt.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outgoing {
    Message {
        text: String,
        images: Vec<ImageInput>,
    },
    Command {
        name: String,
        args: String,
    },
}

impl Outgoing {
    /// A command when `text` is `/<name>` or `/<name> <args>`, else a
    /// message. A name is made of letters, digits and `_ . : -`, so a path
    /// such as `/etc/hosts is odd` stays a message. A command takes no
    /// images: dropping them silently would hide a mistake of the command
    /// line.
    pub fn of(text: String, images: Vec<ImageInput>) -> Result<Self, String> {
        let Some((name, args)) = split_command(&text) else {
            return Ok(Self::Message { text, images });
        };
        if !images.is_empty() {
            return Err(format!(
                "--image goes with a message for the model, and {text:?} is a command"
            ));
        }
        Ok(Self::Command {
            name: name.to_string(),
            args: args.to_string(),
        })
    }

    pub fn request(&self, session_id: &str) -> ClientRequest {
        let session_id = session_id.to_string();
        match self {
            Self::Message { text, images } => ClientRequest::SendMessage {
                session_id,
                content: text.clone(),
                mentions: Vec::new(),
                images: images.clone(),
            },
            Self::Command { name, args } => ClientRequest::RunCommand {
                session_id,
                name: name.clone(),
                args: args.clone(),
                origin: rb_ipc::CommandOrigin::Headless,
            },
        }
    }
}

/// The command name and the words after it, when `text` names one.
fn split_command(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let (name, args) = match rest.split_once(char::is_whitespace) {
        Some((name, args)) => (name, args.trim()),
        None => (rest, ""),
    };
    let word = |c: char| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | ':' | '-');
    (!name.is_empty() && name.chars().all(word)).then_some((name, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_leading_slash_and_a_name_make_a_command() {
        assert_eq!(
            split_command("/compact keep the API notes"),
            Some(("compact", "keep the API notes"))
        );
        assert_eq!(
            split_command("  /kit:hello  Ada \n"),
            Some(("kit:hello", "Ada"))
        );
        assert_eq!(split_command("/review"), Some(("review", "")));
        assert_eq!(split_command("/a.b-c_d"), Some(("a.b-c_d", "")));
    }

    #[test]
    fn a_path_or_plain_text_stays_a_message() {
        for text in [
            "/",
            "/ compact",
            "/etc/hosts is odd",
            "/tmp/x.rs",
            "fix /compact",
            "explain this",
            "",
        ] {
            assert_eq!(split_command(text), None, "{text:?}");
        }
    }

    #[test]
    fn images_go_with_a_message_and_a_command_refuses_them() {
        let image = ImageInput::Upload(rb_ipc::ImagePayload {
            name: "a.png".into(),
            media_type: "image/png".into(),
            data: String::new(),
        });
        assert!(Outgoing::of("look".into(), vec![image.clone()]).is_ok());
        let err = Outgoing::of("/compact".into(), vec![image]).unwrap_err();
        assert!(err.contains("--image"), "{err}");
    }

    #[test]
    fn a_command_goes_out_as_run_command_with_the_headless_origin() {
        let request = Outgoing::of("/compact now".into(), Vec::new())
            .unwrap()
            .request("s1");
        assert!(matches!(
            request,
            ClientRequest::RunCommand { ref session_id, ref name, ref args, origin: rb_ipc::CommandOrigin::Headless }
                if session_id == "s1" && name == "compact" && args == "now"
        ));
        let request = Outgoing::of("hello".into(), Vec::new())
            .unwrap()
            .request("s1");
        assert!(matches!(
            request,
            ClientRequest::SendMessage { ref content, .. } if content == "hello"
        ));
    }
}
