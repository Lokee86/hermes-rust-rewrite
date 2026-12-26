use super::*;
use std::io::{Read, Write};

/// A screen of `w`×`h` that answers one full update request with a Raw rectangle of `colour`
/// (B, G, R as the client asked) covering everything.
#[cfg(unix)]
fn fake_screen(w: u16, h: u16, colour: [u8; 3]) -> std::os::unix::net::UnixStream {
    let (client, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
    std::thread::spawn(move || {
        server.write_all(b"RFB 003.008\n").unwrap();
        let mut version = [0; 12];
        server.read_exact(&mut version).unwrap();
        server.write_all(&[1, 1]).unwrap();
        let mut chosen = [0; 1];
        server.read_exact(&mut chosen).unwrap();
        assert_eq!(chosen, [1]);
        server.write_all(&0u32.to_be_bytes()).unwrap();
        let mut shared = [0; 1];
        server.read_exact(&mut shared).unwrap();
        let mut init = Vec::new();
        init.extend(w.to_be_bytes());
        init.extend(h.to_be_bytes());
        init.extend([0; 16]);
        init.extend(3u32.to_be_bytes());
        init.extend(b"bot");
        server.write_all(&init).unwrap();
        let mut format = [0; 20];
        server.read_exact(&mut format).unwrap();
        let mut head = [0; 4];
        server.read_exact(&mut head).unwrap();
        let mut encodings = vec![0; u16::from_be_bytes([head[2], head[3]]) as usize * 4];
        server.read_exact(&mut encodings).unwrap();
        let mut request = [0; 10];
        server.read_exact(&mut request).unwrap();
        assert_eq!(request[0], 3);
        let mut update = vec![0, 0, 0, 1];
        for v in [0u16, 0, w, h] { update.extend(v.to_be_bytes()); }
        update.extend(0i32.to_be_bytes());
        for _ in 0..usize::from(w) * usize::from(h) { update.extend([colour[0], colour[1], colour[2], 0]); }
        server.write_all(&update).unwrap();
    });
    client
}

#[cfg(unix)]
#[test]
fn a_grabbed_frame_is_the_screen_in_rgba_and_its_thumbnail_is_a_jpeg_that_fits() {
    let frame = rfb::grab(&mut fake_screen(1440, 900, [10, 20, 200])).unwrap();
    assert_eq!((frame.width, frame.height), (1440, 900));
    assert_eq!(&frame.rgba[..4], &[200, 20, 10, 255], "BGRX from the screen becomes RGBA");
    let jpeg = jpeg(&frame, THUMB_MAX).unwrap();
    let decoded = image::load_from_memory(&jpeg).unwrap();
    assert!(decoded.width() <= 960 && decoded.height() <= 600, "{}x{}", decoded.width(), decoded.height());
    assert_eq!(decoded.width(), 960);
}

#[test]
fn a_rectangle_outside_the_screen_is_refused_not_drawn() {
    let mut frame = rfb::Frame { width: 4, height: 4, rgba: vec![0; 64] };
    let mut message = vec![0, 0, 0, 1];
    for v in [2u16, 2, 4, 4] { message.extend(v.to_be_bytes()); }
    message.extend(0i32.to_be_bytes());
    message.extend(vec![0; 64]);
    assert!(rfb::read(&mut message.as_slice(), &mut frame).is_err());
}

#[test]
fn a_screen_that_wants_a_password_is_refused() {
    let mut server: Vec<u8> = b"RFB 003.008\n".to_vec();
    server.extend([1, 2]);
    let mut stream = std::io::Cursor::new(server);
    let mut both = ReadWrite(&mut stream, Vec::new());
    assert!(rfb::handshake(&mut both).unwrap_err().to_string().contains("password"));
}

struct ReadWrite<'a, R>(&'a mut R, Vec<u8>);
impl<R: Read> Read for ReadWrite<'_, R> { fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> { self.0.read(buf) } }
impl<R> Write for ReadWrite<'_, R> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> { self.1.extend_from_slice(buf); Ok(buf.len()) }
    fn flush(&mut self) -> std::io::Result<()> { Ok(()) }
}

#[test]
fn one_viewer_takes_over_others_are_refused_and_only_they_or_a_force_hand_back() {
    let home = tempfile::tempdir().unwrap();
    assert!(!lease::get(home.path()).human(), "the agent drives by default");
    let held = lease::acquire(home.path(), "viewer-a", "take over").unwrap();
    assert!(held.held_by("viewer-a"));
    assert_eq!(lease::acquire(home.path(), "viewer-a", "again").unwrap().epoch, held.epoch, "taking what you hold changes nothing");
    assert!(lease::acquire(home.path(), "viewer-b", "mine").is_err());
    assert!(lease::release(home.path(), "viewer-b", false).is_err());
    assert!(lease::get(home.path()).held_by("viewer-a"));
    let mut inputs = Vec::new();
    lease::while_held(home.path(), "viewer-a", held.epoch, || { inputs.push(1); Ok(()) }).unwrap();
    let back = lease::release(home.path(), "viewer-b", true).unwrap();
    assert!(!back.human());
    assert!(back.epoch > held.epoch, "every change raises the epoch");
    let new = lease::acquire(home.path(), "viewer-a", "take over again").unwrap();
    let still_held = lease::release_after_close(home.path(), "viewer-a", held.epoch).unwrap();
    assert_eq!(still_held.epoch, new.epoch);
    assert!(still_held.held_by("viewer-a"));
    lease::while_held(home.path(), "viewer-a", held.epoch, || { inputs.push(2); Ok(()) }).unwrap();
    lease::while_held(home.path(), "viewer-a", new.epoch, || { inputs.push(3); Ok(()) }).unwrap();
    assert_eq!(inputs, [1, 3]);
    let public = lease::public_view(&held);
    assert!(public["viewer_id"].is_null());
    assert_eq!(public["viewer_hash"], lease::viewer_hash("viewer-a"));
}

#[test]
fn a_delayed_hand_back_cannot_release_a_replacement_viewer() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let first = lease::acquire(root, "viewer-a", "initial").unwrap();
    let back = lease::release_observed(root, "viewer-a", first.epoch, false).unwrap();
    assert!(!back.human());
    let second = lease::acquire(root, "viewer-b", "replacement").unwrap();

    let current = lease::release_observed(root, "operator", first.epoch, true).unwrap();
    assert!(current.held_by("viewer-b"), "the force button was drawn for the first viewer");
    assert_eq!(current.epoch, second.epoch);
    assert!(lease::get(root).held_by("viewer-b"));
    assert!(lease::release_observed(root, "operator", second.epoch, false).unwrap().held_by("viewer-b"));

    let forced = lease::release_observed(root, "operator", second.epoch, true).unwrap();
    assert!(!forced.human());
    assert_eq!(forced.epoch, second.epoch + 1);
    let repeated = lease::release_observed(root, "operator", forced.epoch, true).unwrap();
    assert_eq!(repeated.epoch, forced.epoch, "the agent already has control");
}

#[test]
fn a_queued_hand_back_does_not_revoke_a_new_takeover_by_the_same_viewer() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let old = lease::acquire(root, "viewer", "first").unwrap();
    lease::release(root, "viewer", false).unwrap();
    let new = lease::acquire(root, "viewer", "second").unwrap();
    let kept = lease::release_observed(root, "viewer", old.epoch, false).unwrap();
    assert!(kept.held_by("viewer"));
    assert_eq!(kept.epoch, new.epoch);
    assert_eq!(lease::get(root).epoch, new.epoch);
}

#[test]
fn an_unreadable_lease_keeps_the_agent_out() {
    let home = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(home.path().join("bot-desktop")).unwrap();
    std::fs::write(home.path().join("bot-desktop/lease.json"), b"{not json").unwrap();
    let unreadable = lease::get(home.path());
    assert!(unreadable.human());
    assert!(unreadable.viewer_id.is_none());
    assert!(lease::acquire(home.path(), "viewer-a", "").is_err(), "nobody takes a corrupt lease");
    assert!(!lease::release(home.path(), "viewer-a", true).unwrap().human(), "a force hand back repairs it");
}

#[cfg(unix)]
#[test]
fn no_thumbnail_is_taken_while_a_human_holds_the_screen_or_it_is_off() {
    let home = tempfile::tempdir().unwrap();
    let desktop = Desktop::new(home.path(), "bot");
    assert_eq!(desktop.thumbnail().unwrap(), None, "off");
    lease::acquire(home.path(), "viewer-a", "").unwrap();
    assert_eq!(desktop.thumbnail().unwrap(), None, "held");
}

#[test]
fn the_status_says_where_screens_run_and_what_is_missing() {
    let home = tempfile::tempdir().unwrap();
    let status = Desktop::new(home.path(), "bot").status();
    assert_eq!(status.supported, cfg!(target_os = "linux"));
    assert!(!status.running);
    assert_eq!(status.installed, status.missing.is_empty());
    if !status.supported || !status.installed {
        assert!(Desktop::new(home.path(), "bot").start(Duration::from_secs(1)).is_err());
    }
    let invalid = tempfile::NamedTempFile::new().unwrap();
    assert!(Desktop::new(invalid.path(), "bot").start(Duration::ZERO).is_err());
}

/// The whole screen on a real host: CI's bot-screen job installs TigerVNC and Xfce and runs it.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "needs Xvnc and the Xfce core on this host"]
fn a_real_screen_starts_shows_its_picture_hides_it_under_a_human_and_stops() {
    let home = tempfile::tempdir().unwrap();
    let desktop = Desktop::new(home.path(), "e2e");
    let status = desktop.start(Duration::from_secs(60)).unwrap_or_else(|error| {
        panic!("{error:#}\n{}", std::fs::read_to_string(desktop.dir().join("launcher.log")).unwrap_or_default())
    });
    assert!(status.running && status.display.is_some(), "{status:?}");
    assert_eq!(desktop.start(Duration::from_secs(5)).unwrap().pid, status.pid, "starting a running screen keeps it");
    std::thread::sleep(Duration::from_secs(3));
    let jpeg = desktop.thumbnail().unwrap().expect("a running screen has a picture");
    let picture = image::load_from_memory(&jpeg).unwrap();
    assert_eq!((picture.width(), picture.height()), (960, 600), "1440×900 scaled to fit");
    let held = lease::acquire(home.path(), "viewer", "").unwrap();
    assert_eq!(desktop.thumbnail().unwrap(), None);
    let stopped = desktop.stop().unwrap();
    let released = lease::get(home.path());
    assert!(!released.human() && released.epoch > held.epoch, "stopping gives control back to the agent");
    assert!(!stopped.running && desktop.launcher_pid().is_none());
    assert!(started(status.pid.unwrap()).is_none(), "the launcher's process group is gone");
}
