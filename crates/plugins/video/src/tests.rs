use super::*;

#[test]
fn empty_partial_and_excess_frames_are_rejected() {
    for size in [0, FRAME - 1, FRAME + 1, FRAME * 7] {
        assert!(sheet(vec![0; size]).is_err());
    }
}

#[test]
fn jpeg_preserves_row_major_frame_colors_and_pads_the_last_row() {
    let colors: [[u8; 3]; 6] = [
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
        [255, 255, 0],
        [255, 0, 255],
        [0, 255, 255],
    ];
    for (frames, size) in [(1, (512, 288)), (3, (1024, 576)), (6, (1024, 864))] {
        let raw = colors[..frames]
            .iter()
            .flat_map(|rgb| rgb.repeat(512 * 288))
            .collect();
        let result = sheet(raw).unwrap();
        assert_eq!(result.frames, frames);
        let image = image::load_from_memory_with_format(&result.jpeg, image::ImageFormat::Jpeg)
            .unwrap()
            .to_rgb8();
        assert_eq!(image.dimensions(), size);
        for (index, color) in colors[..frames].iter().enumerate() {
            let x = index as u32 % 2 * 512 + 256;
            let y = index as u32 / 2 * 288 + 144;
            let pixel = image.get_pixel(x, y);
            assert!(
                pixel.0.iter().zip(color).all(|(a, b)| a.abs_diff(*b) <= 3),
                "tile {index}: {pixel:?}"
            );
        }
        if frames == 3 {
            assert_eq!(image.get_pixel(768, 432).0, [0; 3]);
        }
    }
}

#[tokio::test]
async fn invalid_input_missing_decoder_and_pre_cancel_return_no_image() {
    let cancel = CancellationToken::new();
    let missing = OsStr::new("mercury-no-such-decoder");
    let reason = |result: Result<Storyboard>| result.err().unwrap().to_string();
    let sample = b"0000ftypinvalid";
    assert!(
        reason(decode(b"plain text", &cancel, missing, Duration::ZERO).await).contains("4 MiB")
    );
    let mut big = vec![0; 4 * 1024 * 1024 + 1];
    big[4..8].copy_from_slice(b"ftyp");
    assert!(reason(decode(&big, &cancel, missing, Duration::ZERO).await).contains("4 MiB"));
    big.pop();
    assert!(reason(decode(&big, &cancel, missing, Duration::ZERO).await).contains("FFmpeg"));
    assert!(
        reason(decode(sample, &cancel, missing, Duration::from_secs(1)).await).contains("FFmpeg")
    );
    cancel.cancel();
    assert!(
        reason(decode(sample, &cancel, missing, Duration::from_secs(1)).await)
            .contains("cancelled")
    );
}

#[cfg(unix)]
fn decoder(script: &str) -> tempfile::TempPath {
    use std::{fs, os::unix::fs::PermissionsExt};
    let path = tempfile::NamedTempFile::new().unwrap().into_temp_path();
    fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
    path
}

#[cfg(unix)]
#[tokio::test]
async fn decoder_output_must_fit_six_frames_and_exit_successfully() {
    let cancel = CancellationToken::new();
    let input = b"0000ftypfixture";
    let limit = Duration::from_secs(5);
    let six = "dd if=/dev/zero bs=442368 count=6";
    let exact = decoder(six);
    let result = decode(input, &cancel, exact.as_os_str(), limit)
        .await
        .unwrap();
    assert_eq!(result.frames, 6);
    let extra = decoder(&format!("{six}\nprintf x"));
    let failed = decoder("dd if=/dev/zero bs=442368 count=1\nexit 1");
    for (program, expected) in [(&extra, "frame budget"), (&failed, "Could not decode")] {
        let error = decode(input, &cancel, program.as_os_str(), limit)
            .await
            .err()
            .unwrap();
        assert!(error.to_string().contains(expected), "{error}");
    }
}

fn clip(duration: &str) -> Vec<u8> {
    clip_at_rate(duration, "10")
}

fn clip_at_rate(duration: &str, rate: &str) -> Vec<u8> {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fixture.mp4");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=size=128x72:rate={rate}"),
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440",
            "-t",
            duration,
            "-threads",
            "1",
            "-c:v",
            "mpeg4",
            "-c:a",
            "aac",
        ])
        .arg(&path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::read(path).unwrap()
}

#[tokio::test]
async fn subsecond_and_long_clips_produce_a_single_bounded_jpeg() {
    if !std::process::Command::new("ffmpeg")
        .arg("-version")
        .output()
        .is_ok_and(|output| output.status.success())
    {
        eprintln!("Skipping real MP4 clips because FFmpeg is unavailable");
        return;
    }
    // Frames land at 0, 2.4 and 4.2 seconds. Measuring from 2.4 loses the third window.
    let sparse = clip_at_rate("4.6", "5/3");
    let preview = storyboard(&sparse, &CancellationToken::new()).await.unwrap();
    assert_eq!(preview.frames, 3);
    for (duration, frames, size) in [
        ("0.2", 1, (512, 288)),
        ("4.4", 3, (1024, 576)),
        ("16", 6, (1024, 864)),
    ] {
        let result = storyboard(&clip(duration), &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(result.frames, frames);
        assert_eq!(
            image::guess_format(&result.jpeg).unwrap(),
            image::ImageFormat::Jpeg
        );
        let decoded = image::load_from_memory(&result.jpeg).unwrap();
        assert_eq!((decoded.width(), decoded.height()), size);
        assert!(result.jpeg.len() < 4 * 1024 * 1024);
    }
    assert!(
        storyboard(b"0000ftypbroken", &CancellationToken::new())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn cancelled_and_failed_decodes_release_their_temp_files() {
    let dir = tempfile::tempdir().unwrap();
    let leftovers = || std::fs::read_dir(dir.path()).unwrap().count();
    let input = b"0000ftypfixture";
    let cancel = CancellationToken::new();
    let missing = OsStr::new("mercury-no-such-decoder");
    let error = decode_in(
        input,
        &cancel,
        missing,
        Duration::from_secs(5),
        dir.path().to_path_buf(),
    )
    .await
    .err()
    .unwrap();
    assert!(error.to_string().contains("FFmpeg"), "{error}");
    assert_eq!(leftovers(), 0);
    #[cfg(windows)]
    let quitter = OsStr::new("cmd");
    #[cfg(not(windows))]
    let quitter = OsStr::new("false");
    for timeout in [Duration::from_secs(10), Duration::ZERO] {
        assert!(
            decode_in(input, &cancel, quitter, timeout, dir.path().to_path_buf())
                .await
                .is_err()
        );
        assert_eq!(leftovers(), 0);
    }
    let pending = decode_in(
        input,
        &cancel,
        quitter,
        Duration::from_secs(10),
        dir.path().to_path_buf(),
    );
    let (result, ()) = tokio::join!(biased; pending, async { cancel.cancel() });
    assert!(result.err().unwrap().to_string().contains("cancelled"));
    assert_eq!(leftovers(), 0);
}

#[cfg(unix)]
#[tokio::test]
async fn interrupted_decodes_do_not_return_partial_frames() {
    let slow = decoder("printf x\nexec sleep 5");
    let input = b"0000ftypfixture";
    let cancel = CancellationToken::new();
    let deadline = decode(input, &cancel, slow.as_os_str(), Duration::from_millis(20)).await;
    assert!(deadline.err().unwrap().to_string().contains("timed out"));
    let pending = decode(input, &cancel, slow.as_os_str(), Duration::from_secs(2));
    let (result, ()) = tokio::join!(biased; pending, async { cancel.cancel() });
    assert!(result.err().unwrap().to_string().contains("cancelled"));
}
