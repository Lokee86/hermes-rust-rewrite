//! Local-only MP4 sampling. The caller owns route eligibility and draft admission.
use anyhow::{Context, Result, ensure};
use image::{RgbImage, codecs::jpeg::JpegEncoder, imageops};
use std::{ffi::OsStr, io::Write, path::PathBuf, process::Stdio, sync::Arc, time::Duration};
use tokio::{io::AsyncReadExt, process::Command};
use tokio_util::sync::CancellationToken;

const WIDTH: u32 = 512;
const HEIGHT: u32 = 288;
const FRAME: usize = (WIDTH * HEIGHT * 3) as usize;
const FRAMES: usize = 6;

#[derive(Clone)]
pub struct Storyboard {
    pub jpeg: Arc<[u8]>,
    pub frames: usize,
}

/// Sample the first twelve seconds without audio. No source filenames or metadata go into the JPEG.
pub async fn storyboard(input: &[u8], cancel: &CancellationToken) -> Result<Storyboard> {
    decode(input, cancel, OsStr::new("ffmpeg"), Duration::from_secs(10)).await
}

async fn decode(
    input: &[u8],
    cancel: &CancellationToken,
    decoder: &OsStr,
    timeout: Duration,
) -> Result<Storyboard> {
    decode_in(input, cancel, decoder, timeout, std::env::temp_dir()).await
}

async fn decode_in(
    input: &[u8],
    cancel: &CancellationToken,
    decoder: &OsStr,
    timeout: Duration,
    temp_dir: PathBuf,
) -> Result<Storyboard> {
    ensure!(!cancel.is_cancelled(), "Video sampling cancelled");
    ensure!(
        input.len() <= 4 * 1024 * 1024 && input.get(4..8) == Some(b"ftyp"),
        "Choose an MP4 file up to 4 MiB"
    );
    // A seekable private copy also works for MP4 files with the index at the end.
    let mut file = tempfile::NamedTempFile::new_in(temp_dir)?;
    file.write_all(input)?;
    let path = file.into_temp_path();
    let mut cmd = Command::new(decoder);
    cmd.env_clear();
    if let Some(path) = std::env::var_os("PATH") {
        cmd.env("PATH", path);
    }
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).kill_on_drop(true)
        .args(["-nostdin","-v","error","-xerror","-max_alloc","67108864","-max_pixels","8847360",
            "-threads","1","-filter_threads","1","-protocol_whitelist","file","-f","mov",
            "-enable_drefs","0","-use_absolute_path","0","-t","12","-i"])
        .arg(&path)
        .args(["-map","0:V:0","-an","-sn","-dn","-vf",
            "setpts=PTS-STARTPTS,select='isnan(prev_selected_t)+gt(floor(t/2),floor(prev_selected_t/2))',scale=512:288:force_original_aspect_ratio=decrease,pad=512:288:(ow-iw)/2:(oh-ih)/2,setsar=1",
            "-fps_mode","passthrough","-frames:v","6","-threads","1","-pix_fmt","rgb24","-f","rawvideo","pipe:1"]);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = cmd
        .spawn()
        .context("Video previews require FFmpeg on PATH")?;
    let mut stdout = child
        .stdout
        .take()
        .context("No decoder output")?
        .take((FRAMES * FRAME + 1) as u64);
    let mut data = Vec::new();
    let result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(anyhow::anyhow!("Video sampling cancelled")),
        _ = tokio::time::sleep(timeout) => Err(anyhow::anyhow!("Video sampling timed out")),
        result = async {
            stdout.read_to_end(&mut data).await?;
            ensure!(data.len() <= FRAMES*FRAME, "Decoder output exceeds the frame budget");
            ensure!(child.wait().await?.success(), "Could not decode this MP4");
            Ok::<_,anyhow::Error>(())
        } => result,
    };
    if let Err(error) = result {
        let _ = child.kill().await;
        return Err(error);
    }
    drop(path);
    ensure!(!cancel.is_cancelled(), "Video sampling cancelled");
    sheet(data)
}

fn sheet(raw: Vec<u8>) -> Result<Storyboard> {
    ensure!(
        !raw.is_empty() && raw.len().is_multiple_of(FRAME) && raw.len() <= FRAME * FRAMES,
        "Invalid video frame data"
    );
    let frames = raw.len() / FRAME;
    let columns = (frames as u32).min(2);
    let mut sheet = RgbImage::new(WIDTH * columns, HEIGHT * (frames as u32).div_ceil(columns));
    for (i, chunk) in raw.chunks_exact(FRAME).enumerate() {
        let frame =
            RgbImage::from_raw(WIDTH, HEIGHT, chunk.to_vec()).context("Invalid video frame")?;
        let x = (i as u32 % columns) * WIDTH;
        let y = (i as u32 / columns) * HEIGHT;
        imageops::replace(&mut sheet, &frame, x.into(), y.into());
    }
    let mut jpeg = vec![];
    JpegEncoder::new_with_quality(&mut jpeg, 85).encode_image(&sheet)?;
    Ok(Storyboard {
        jpeg: jpeg.into(),
        frames,
    })
}

#[cfg(test)]
mod tests;
