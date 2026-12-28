use super::{Home, until};
use std::{
    fs,
    io::{Read, Write},
    os::unix::net::UnixStream,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::Duration,
};

fn satellite_available() -> bool {
    Command::new("xwayland-satellite")
        .arg("--test-listenfd-support")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

fn x11_marker_for(wl: &Path) -> PathBuf {
    let nonce = wl
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix("wl-"))
        .expect("wl-<nonce> socket");
    wl.with_file_name(format!("x11-{nonce}"))
}

#[test]
fn socket_activates_xwayland_satellite_and_cleans_up() {
    if !satellite_available() {
        return;
    }
    let home = Home::new();
    let info = home.run(&["open", "--headless", "--size", "800x480"]);
    let name = info["name"].as_str().unwrap();
    let wl = Path::new(info["wayland_display"].as_str().unwrap());
    let marker = x11_marker_for(wl);
    let display = fs::read_to_string(&marker)
        .expect("x11 marker file")
        .trim()
        .to_owned();
    let number: u32 = display
        .strip_prefix(':')
        .expect("DISPLAY starts with ':'")
        .parse()
        .expect("numeric display");

    home.run(&[
        "--session",
        name,
        "send",
        "-b",
        "pane-1",
        "--submit",
        r#"echo "XDISP=$DISPLAY""#,
    ]);
    let expected = format!("XDISP={display}");
    until(|| {
        home.run(&["--session", name, "capture", "-b", "pane-1"])["text"]
            .as_str()
            .unwrap()
            .contains(&expected)
    });

    let unix_path = PathBuf::from(format!("/tmp/.X11-unix/X{number}"));
    let lock_path = PathBuf::from(format!("/tmp/.X{number}-lock"));
    assert!(unix_path.exists());
    assert!(lock_path.exists());

    // First X11 client wakes the lazy socket and gets a valid X11 setup reply.
    let mut client = UnixStream::connect(&unix_path).expect("connect to X11 socket");
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    client
        .write_all(b"l\x00\x0b\x00\x00\x00\x00\x00\x00\x00\x00\x00")
        .unwrap();
    let mut reply = [0u8; 8];
    client.read_exact(&mut reply).expect("X11 setup reply");
    assert_eq!(reply[0], 1, "expected X11 setup success, got {reply:?}");
    drop(client);

    home.run(&["session", "stop", name]);
    assert!(!unix_path.exists(), "X11 socket should be removed on stop");
    assert!(
        !lock_path.exists(),
        "X11 lockfile should be removed on stop"
    );
    assert!(!marker.exists(), "x11 marker should be removed on stop");
}

#[test]
fn explicit_display_env_skips_automatic_xwayland() {
    let home = Home::new();
    home.config("[env]\nDISPLAY = \":99\"\n");
    let info = home.run(&["open", "--headless", "--size", "800x480"]);
    let name = info["name"].as_str().unwrap();
    let wl = Path::new(info["wayland_display"].as_str().unwrap());
    assert!(!x11_marker_for(wl).exists());

    home.run(&[
        "--session",
        name,
        "send",
        "-b",
        "pane-1",
        "--submit",
        r#"echo "XDISP=$DISPLAY""#,
    ]);
    until(|| {
        home.run(&["--session", name, "capture", "-b", "pane-1"])["text"]
            .as_str()
            .unwrap()
            .contains("XDISP=:99")
    });
}
