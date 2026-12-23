//! What needs unprivileged user namespaces: CI skips these by name.

use super::*;

#[test]
fn the_private_tmp_is_capped_private_and_seen_as_the_user() {
    let marker = format!("rb-harness-probe-{}", std::process::id());
    let script = format!(
        "df -k /tmp | tail -n 1; df -i /tmp | tail -n 1; id -u; id -g; echo x > /tmp/{marker}; \
         ls /tmp"
    );
    let out = in_namespace("8m", 500, &script);
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    let blocks: Vec<&str> = lines[0].split_whitespace().collect();
    let inodes: Vec<&str> = lines[1].split_whitespace().collect();
    assert_eq!((blocks[0], blocks[1]), ("tmpfs", "8192"), "{stdout}");
    assert_eq!((inodes[0], inodes[1]), ("tmpfs", "500"), "{stdout}");
    // SAFETY: plain getters.
    let (uid, gid) = unsafe { (libc::getuid(), libc::getgid()) };
    assert_eq!(lines[2], uid.to_string());
    assert_eq!(lines[3], gid.to_string());
    // The file was there inside, alone in a /tmp of its own, and the host's
    // /tmp never saw it.
    assert_eq!(lines[4..], [marker.as_str()]);
    assert!(!std::path::Path::new("/tmp").join(&marker).exists());
}

#[test]
fn filling_the_private_tmp_fails_inside_and_leaves_the_host_alone() {
    let marker = format!("rb-harness-fill-{}", std::process::id());
    let script = format!("head -c 4000000 /dev/zero > /tmp/{marker}; echo status $?");
    let out = in_namespace("1m", 100, &script);
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(!stdout.contains("status 0"), "{stdout}");
    assert!(stderr.contains("No space left on device"), "{stderr}");
    assert!(!std::path::Path::new("/tmp").join(&marker).exists());
}

/// The parent of each process under `root`, from the host's /proc.
fn descendants(root: u32) -> Vec<(u32, char)> {
    let mut parent = std::collections::HashMap::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(stat) = std::fs::read_to_string(entry.path().join("stat")) else {
            continue;
        };
        // `pid (comm) state ppid ...`: the comm may hold spaces.
        let rest = &stat[stat.rfind(')').unwrap() + 2..];
        let mut fields = rest.split(' ');
        let state = fields.next().unwrap().chars().next().unwrap();
        let ppid: u32 = fields.next().unwrap().parse().unwrap();
        parent.insert(pid, (ppid, state));
    }
    let under = |mut pid: u32| loop {
        match parent.get(&pid) {
            Some(&(ppid, _)) if ppid == root => return true,
            Some(&(ppid, _)) if ppid > 1 => pid = ppid,
            _ => return false,
        }
    };
    parent
        .iter()
        .filter(|&(&pid, _)| under(pid))
        .map(|(&pid, &(_, state))| (pid, state))
        .collect()
}

/// An orphan in the namespace is reaped when it ends: none stays a zombie.
#[test]
fn the_namespace_reaps_its_orphans() {
    let dir = TestDir::new();
    // The orphan says it is about to end; a moment later, which the shell
    // keeps, the shell says so and the test looks.
    let script = "(sh -c 'echo > /tmp/ending' &); \
                  while [ ! -e /tmp/ending ]; do :; done; sleep 0.3; echo look; sleep 5";
    let mut child = harness(&dir)
        .args(["ns-exec", "--", "sh", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("runs the harness");
    let mut line = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut line)
        .unwrap();
    let zombies: Vec<_> = descendants(child.id())
        .into_iter()
        .filter(|&(_, state)| state == 'Z')
        .collect();
    let _ = child.kill();
    let output = child.wait_with_output().unwrap();
    assert_eq!(line.trim(), "look", "{output:?}");
    assert!(zombies.is_empty(), "zombies under the harness: {zombies:?}");
}

/// A harness killed outright leaves its socket and nothing else, and the
/// next start takes the socket's place.
#[test]
fn a_killed_harness_leaves_only_its_socket_and_the_next_start_replaces_it() {
    let dir = TestDir::new();
    let socket = dir.join("rb-harness/k.sock");
    let mut child = harness(&dir)
        .args([
            "--name",
            "k",
            "start",
            "--headless",
            "--foreground",
            "--size",
            "60x20",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("starts");
    // The harness prints its socket once it answers.
    let mut ready = String::new();
    std::io::BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut ready)
        .unwrap();
    assert_eq!(ready.trim(), socket.to_string_lossy());
    child.kill().unwrap();
    child.wait().unwrap();
    let left: Vec<String> = std::fs::read_dir(dir.join("rb-harness"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(left, ["k.sock"], "the socket and nothing else");
    // The next start replaces the stale socket.
    let started = harness(&dir)
        .args(["--name", "k", "start", "--headless", "--size", "60x20"])
        .output()
        .unwrap();
    assert!(started.status.success(), "{started:?}");
    let stopped = harness(&dir)
        .args(["--name", "k", "stop"])
        .output()
        .unwrap();
    assert!(stopped.status.success(), "{stopped:?}");
    assert!(!socket.exists());
}

/// What the harness starts sees the private runtime dir and none of the
/// host's sockets: a `rustbucket` it runs finds no daemon of the user's.
#[test]
fn a_child_sees_the_private_environment() {
    let dir = TestDir::new();
    let run = |args: &[&str]| {
        let out = harness(&dir)
            .env("SSH_AUTH_SOCK", "/host/agent.sock")
            .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/host/bus")
            .args(["--name", "env"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["start", "--headless", "--size", "120x30"]);
    run(&["prompt", "Show the environment."]);
    let printenv = r#"{"command":"echo run=$XDG_RUNTIME_DIR data=$RUSTBUCKET_DATA_DIR ssh=${SSH_AUTH_SOCK:-none} bus=${DBUS_SESSION_BUS_ADDRESS:-none}"}"#;
    run(&["approve", "shell", printenv]);
    run(&["key", "y"]);
    let screen = run(&["screen"]);
    run(&["stop"]);
    assert!(
        screen.contains("run=/tmp/rb-harness/run data=/tmp/rb-harness/state ssh=none bus=none"),
        "{screen}"
    );
}

/// Exercise the real Markdown layout and the helper process. Each picture
/// must sit between the two paragraphs in the same assistant message.
#[test]
fn diagrams_render_between_paragraphs_in_the_transcript() {
    let dir = TestDir::new();
    let run = |args: &[&str]| {
        let out = harness(&dir)
            .env("RB_HARNESS_GRAPHICS", "1")
            .args(["--name", "diagrams"])
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["start", "--headless", "--size", "120x36"]);
    let snapshot = dir.join("inline.svg");
    let mut captures = Vec::new();
    for (lang, source) in [
        ("mermaid", "flowchart LR\n A --> B"),
        (
            "excalidraw",
            r#"{"type":"excalidraw","version":2,"elements":[{"id":"box","type":"rectangle","x":0,"y":0,"width":120,"height":90}],"files":{}}"#,
        ),
    ] {
        run(&["prompt", "Show the drawing"]);
        run(&[
            "say",
            &format!("Before {lang}\n\n```{lang}\n{source}\n```\n\nAfter {lang}"),
        ]);
        let mut screen = run(&["screen"]);
        for _ in 0..200 {
            if !screen.contains("Rendering…") {
                break;
            }
            run(&["wait", "100"]);
            screen = run(&["screen"]);
        }
        run(&["snapshot", snapshot.to_str().unwrap()]);
        let svg = std::fs::read_to_string(&snapshot).unwrap();
        run(&["cmd", "/diagrams"]);
        run(&["key", "s"]);
        captures.push((lang, source, screen, svg, run(&["screen"])));
        run(&["key", "esc"]);
    }
    run(&["stop"]);
    for (lang, source, screen, svg, viewer) in captures {
        let before = screen.find(&format!("Before {lang}")).unwrap();
        let after = screen.find(&format!("After {lang}")).unwrap();
        assert!(
            screen[before..after].contains("[ Copy image ]  [ Export ]"),
            "{screen}"
        );
        assert!(!screen.contains("/diagrams"), "{screen}");
        assert!(svg.contains("data:image/png;base64,"), "{screen}");
        if lang == "excalidraw" {
            assert!(screen[before..after].lines().count() >= 24, "{screen}");
        }
        assert!(viewer.contains(&source[..10]), "{viewer}");
    }
}
