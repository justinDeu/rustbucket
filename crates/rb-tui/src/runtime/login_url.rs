//! The host's URL handler, as `rb.ui.open_url` reaches it. Only a
//! deliberate action (the provider picker's `o`) may launch it: the URL a
//! login flow reports is drawn, wrapped and scrolled, but never followed
//! on its own.

/// The status line an explicit URL action draws. `open` and `copy` are the
/// host's two ways of acting on a sign-in URL; only the named one runs.
pub(crate) fn url_action<O, C, OE, CE>(url: &str, action: char, open: O, copy: C) -> String
where
    O: FnOnce(&str) -> Result<(), OE>,
    C: FnOnce(&str) -> Result<(), CE>,
    OE: std::fmt::Display,
    CE: std::fmt::Display,
{
    match action {
        'o' => match open(url) {
            Ok(()) => "Browser opened; complete sign-in there".into(),
            Err(error) => format!("Could not open browser: {error}"),
        },
        'c' => match copy(url) {
            Ok(()) => "Full sign-in URL copied".into(),
            Err(error) => format!("Could not copy URL: {error}"),
        },
        _ => unreachable!(),
    }
}

/// The host's launcher, as the `rb.ui.open_url` registry holds it: it only
/// starts the program. The scheme and character checks live in
/// `launch_login_url`, which every caller goes through, so a swapped
/// launcher (a test's) is still fenced the same way.
pub(crate) fn spawn_login_url(url: &str) -> std::io::Result<()> {
    if crate::clipboard::host_effects_off() {
        return Ok(());
    }
    let (program, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
        ("open", &[])
    } else if cfg!(target_os = "windows") {
        ("cmd", &["/C", "start"])
    } else {
        ("xdg-open", &[])
    };
    let mut child = std::process::Command::new(program)
        .args(args)
        .arg(url)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    // Reaped off the UI thread, so a finished launcher leaves no zombie.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// A URL reaches the launcher only when it is an http(s) URL with a host
/// and carries no control or edge whitespace: the host's handler must not
/// be pointed at a local file or a shell line.
pub(crate) fn launch_login_url(
    url: &str,
    launch: impl FnOnce(&str) -> std::io::Result<()>,
) -> std::io::Result<()> {
    if url.chars().any(char::is_control) || url.trim() != url {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "sign-in URL contains invalid whitespace or control characters",
        ));
    }
    let parsed = reqwest::Url::parse(url).map_err(std::io::Error::other)?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "sign-in URL must be http(s) with a host",
        ));
    }
    launch(url)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_http_urls_with_hosts_reach_the_launcher() {
        for url in [
            "https://auth.example/path?state=raw%20value",
            "http://localhost/login",
        ] {
            let mut called = false;
            launch_login_url(url, |raw| {
                called = true;
                assert_eq!(raw, url);
                Ok(())
            })
            .unwrap();
            assert!(called);
        }
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "custom://host/path",
            "https://",
            "not a url",
            "https://bad host/path",
            "https://auth.example/\nfile:///etc/passwd",
            " https://auth.example/",
        ] {
            launch_login_url(url, |_| -> std::io::Result<()> { panic!("launched {url}") })
                .unwrap_err();
        }
    }

    #[test]
    fn explicit_actions_receive_the_complete_url_and_only_the_selected_action_runs() {
        let url = format!("https://auth.example/authorize?state={}", "x".repeat(600));
        let copied = std::cell::RefCell::new(String::new());
        let status = url_action(
            &url,
            'c',
            |_| -> Result<(), &'static str> { panic!("browser launched on copy") },
            |value| -> Result<(), &'static str> {
                *copied.borrow_mut() = value.to_string();
                Ok(())
            },
        );
        assert_eq!(status, "Full sign-in URL copied");
        assert_eq!(*copied.borrow(), url);
        let opened = std::cell::RefCell::new(String::new());
        url_action(
            &url,
            'o',
            |value| -> Result<(), &'static str> {
                *opened.borrow_mut() = value.to_string();
                Ok(())
            },
            |_| -> Result<(), &'static str> { panic!("clipboard used on open") },
        );
        assert_eq!(*opened.borrow(), url);
    }
}
