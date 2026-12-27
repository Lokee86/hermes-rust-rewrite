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
    assert_eq!(desktop.screenshot().unwrap(), None);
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


#[test]
fn agent_admission_refuses_while_a_person_holds_the_lease() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    assert_eq!(lease::agent_epoch(root).unwrap(), 0, "the agent drives by default");
    let held = lease::acquire(root, "viewer-a", "take over").unwrap();
    assert!(lease::agent_epoch(root).unwrap_err().to_string().contains("human holds the screen"));
    let back = lease::release(root, "viewer-a", false).unwrap();
    assert_eq!(lease::agent_epoch(root).unwrap(), back.epoch);
    assert_eq!(back.epoch, held.epoch + 1);
}

#[test]
fn while_agent_epoch_writes_only_under_the_admitted_epoch() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let mut inputs = Vec::new();
    let admitted = lease::agent_epoch(root).unwrap();
    assert!(lease::while_agent_epoch(root, admitted, || { inputs.push("admitted"); Ok(()) }).unwrap());
    lease::acquire(root, "viewer-a", "take over").unwrap();
    assert!(!lease::while_agent_epoch(root, admitted, || { inputs.push("held"); Ok(()) }).unwrap());
    let back = lease::release(root, "viewer-a", false).unwrap();
    assert!(!lease::while_agent_epoch(root, admitted, || { inputs.push("stale"); Ok(()) }).unwrap());
    assert!(lease::while_agent_epoch(root, back.epoch, || { inputs.push("fresh"); Ok(()) }).unwrap());
    assert_eq!(inputs, ["admitted", "fresh"]);
}

#[test]
fn retire_observed_runs_only_while_the_epoch_holds() {
    let home = tempfile::tempdir().unwrap();
    let root = home.path();
    let mut stops = 0;
    let admitted = lease::agent_epoch(root).unwrap();
    lease::acquire(root, "viewer-a", "take over").unwrap();
    lease::release(root, "viewer-a", false).unwrap();
    assert!(!lease::retire_observed(root, admitted, || { stops += 1; Ok(()) }).unwrap(), "stale after takeover");
    assert_eq!(stops, 0);
    let current = lease::agent_epoch(root).unwrap();
    assert!(lease::retire_observed(root, current, || { stops += 1; Ok(()) }).unwrap());
    assert_eq!(stops, 1);
    let after = lease::get(root);
    assert!(!after.human());
    assert_eq!(after.epoch, current + 1, "the claim raises the epoch");
}

/// The launcher check reads /proc and requires the PID to lead its own process group.
#[cfg(target_os = "linux")]
fn running_home(home: &std::path::Path) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let dir = home.join("bot-desktop");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("env"), "DISPLAY=:41\n").unwrap();
    let child = std::process::Command::new("sleep").arg("30").process_group(0).spawn().unwrap();
    let pid = child.id();
    std::fs::write(dir.join("launcher.pid"), format!("{pid} {}\n", started(pid).unwrap())).unwrap();
    child
}

/// Pause before ServerInit so the client must finish the handshake after the handoff.
#[cfg(target_os = "linux")]
fn paused_screen(path: &std::path::Path) -> (
    std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>, std::thread::JoinHandle<Vec<u8>>,
) {
    let listener = std::os::unix::net::UnixListener::bind(path).unwrap();
    let (paused_tx, paused_rx) = std::sync::mpsc::channel();
    let (resume_tx, resume_rx) = std::sync::mpsc::channel::<()>();
    let reader = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream.write_all(b"RFB 003.008\n").unwrap();
        let mut version = [0u8; 12];
        stream.read_exact(&mut version).unwrap();
        stream.write_all(&[1, 1]).unwrap();
        let mut chosen = [0u8; 1];
        stream.read_exact(&mut chosen).unwrap();
        assert_eq!(chosen, [1]);
        stream.write_all(&0u32.to_be_bytes()).unwrap();
        let mut shared = [0u8; 1];
        stream.read_exact(&mut shared).unwrap();
        paused_tx.send(()).unwrap();
        resume_rx.recv().unwrap();
        let mut init = Vec::new();
        init.extend(1440u16.to_be_bytes());
        init.extend(900u16.to_be_bytes());
        init.extend([0u8; 16]);
        init.extend(0u32.to_be_bytes());
        stream.write_all(&init).unwrap();
        let mut format = [0u8; 20];
        stream.read_exact(&mut format).unwrap();
        let mut head = [0u8; 4];
        stream.read_exact(&mut head).unwrap();
        let mut encodings = vec![0u8; u16::from_be_bytes([head[2], head[3]]) as usize * 4];
        stream.read_exact(&mut encodings).unwrap();
        stream.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        let mut input = Vec::new();
        loop {
            let mut buf = [0u8; 64];
            match stream.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => input.extend_from_slice(&buf[..read]),
                Err(error) if matches!(error.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => break,
                Err(error) => panic!("{error}"),
            }
        }
        input
    });
    (resume_tx, paused_rx, reader)
}

#[cfg(target_os = "linux")]
fn with_paused_input(takeover: impl FnOnce(&std::path::Path) + Send + 'static, outcome: impl FnOnce(bool, Vec<u8>) + Send + 'static) {
    let home = tempfile::tempdir().unwrap();
    let mut child = running_home(home.path());
    let (resume, paused, reader) = paused_screen(&home.path().join("bot-desktop/rfb.sock"));
    let epoch = lease::agent_epoch(home.path()).unwrap();
    let sent = rfb::key(true, 0x61);
    let path = home.path().to_owned();
    let input = std::thread::spawn(move || Desktop::new(&path, "bot").send_input_observed(epoch, &sent).unwrap());
    paused.recv_timeout(Duration::from_secs(5)).unwrap();
    takeover(home.path());
    resume.send(()).unwrap();
    let written = input.join().unwrap();
    let received = reader.join().unwrap();
    terminate_child(&mut child);
    outcome(written, received);
    assert_eq!(sent.len(), 8);
}

#[cfg(target_os = "linux")]
#[test]
fn an_input_exchange_is_written_after_the_handshake_when_the_lease_epoch_holds() {
    with_paused_input(|_| {}, |written, received| {
        assert!(written, "the admitted epoch still held");
        assert_eq!(received, rfb::key(true, 0x61), "the screen received the key messages");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn a_takeover_claimed_during_the_handshake_refuses_the_stale_input() {
    with_paused_input(
        |home| { lease::acquire(home, "viewer-a", "takeover").unwrap(); },
        |written, received| {
            assert!(!written, "a takeover during the handshake made the input stale");
            assert!(received.is_empty(), "nothing reached the human's screen");
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_takeover_and_hand_back_during_the_handshake_still_refuses_the_stale_input() {
    with_paused_input(
        |home| {
            let held = lease::acquire(home, "viewer-a", "takeover").unwrap();
            lease::release_observed(home, "viewer-a", held.epoch, false).unwrap();
            assert_eq!(lease::agent_epoch(home).unwrap(), held.epoch + 1, "the hand-back raised the epoch again");
        },
        |written, received| {
            assert!(!written, "a hand-back does not make the old exchange current");
            assert!(received.is_empty(), "stale input never reaches the screen");
        },
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_stale_retirement_does_not_stop_a_screen_taken_over_meanwhile() {
    let home = tempfile::tempdir().unwrap();
    let mut child = running_home(home.path());
    let dir = home.path().join("bot-desktop");
    let desktop = Desktop::new(home.path(), "bot");
    // The published socket path exists, but there is no server behind it.
    std::fs::write(desktop.socket_path(), b"").unwrap();
    assert!(desktop.running());
    assert!(desktop.screenshot().is_err(), "a failed connection must not return a picture");
    let admitted = lease::agent_epoch(home.path()).unwrap();
    let held = lease::acquire(home.path(), "viewer-a", "takeover").unwrap();
    assert_eq!(desktop.screenshot().unwrap(), None, "no connection during a takeover");
    lease::release(home.path(), "viewer-a", false).unwrap();
    assert!(!retire_screen(home.path(), admitted).unwrap(), "the retirement was decided before the takeover");
    assert!(child.try_wait().unwrap().is_none(), "the screen keeps running");
    assert!(dir.join("launcher.pid").exists() && !lease::get(home.path()).human());
    let current = lease::agent_epoch(home.path()).unwrap();
    assert_eq!(current, held.epoch + 1);
    assert!(retire_screen(home.path(), current).unwrap(), "the fresh decision retires the screen");
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline && child.try_wait().unwrap().is_none() {
        std::thread::sleep(Duration::from_millis(25));
    }
    assert!(child.try_wait().unwrap().is_some(), "the launcher's process group was ended");
    assert!(!dir.join("launcher.pid").exists(), "the published files were cleared");
    let after = lease::get(home.path());
    assert!(!after.human() && after.epoch == current + 1, "the lease was handed back by the claim");
}

#[test]
fn explicit_stop_releases_the_lease_and_returns_the_profile_status() {
    let home = tempfile::tempdir().unwrap();
    let desktop = Desktop::new(home.path(), "bot");
    lease::acquire(home.path(), "viewer-a", "takeover").unwrap();
    let status = desktop.stop().unwrap();
    assert_eq!(status.profile, "bot");
    assert!(!status.running);
    assert!(!lease::get(home.path()).human());
}

#[test]
fn retiring_a_profile_without_a_screen_is_a_successful_no_op() {
    let home = tempfile::tempdir().unwrap();
    let admitted = lease::agent_epoch(home.path()).unwrap();
    assert!(retire_screen(home.path(), admitted).unwrap(), "nothing to stop is retired");
}
