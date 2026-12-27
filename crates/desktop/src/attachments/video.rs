//! Prepare local storyboards and restore saved previews.
use iced::widget::image::Handle;
use mercury_engine::{Attachment, CancellationToken};
use mercury_video_plugin::Storyboard;
use std::path::{Path, PathBuf};
use uuid::Uuid;

#[derive(Clone)]
pub(crate) struct Request {
    pub(super) job: Uuid,
    pub(super) session: String,
    pub(super) epoch: u64,
    pub(super) draft: u64,
    pub(super) owner: u64,
    pub(super) model: String,
    pub(super) group: Option<String>,
}

pub(super) fn is_mp4(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
}

pub(super) async fn prepare(
    path: PathBuf,
    cancel: CancellationToken,
) -> anyhow::Result<Storyboard> {
    let (_, data) = tokio::task::spawn_blocking(move || Attachment::read_selected(&path)).await??;
    mercury_video_plugin::storyboard(&data, &cancel).await
}

pub(super) fn sampling_notice() -> &'static str {
    super::tr(
        "Attached sampled frames from the first 12 seconds. Audio and later footage are omitted.",
    )
}

// Saved previews use one or two columns of 512 × 288 frames.
fn dimensions(name: &str) -> Option<(u32, u32)> {
    match name
        .strip_prefix("video-")?
        .strip_suffix("-frames-no-audio.jpg")?
    {
        "1" => Some((512, 288)),
        "2" => Some((1024, 288)),
        "3" | "4" => Some((1024, 576)),
        "5" | "6" => Some((1024, 864)),
        _ => None,
    }
}

pub(super) fn previews(directory: &Path, saved: &[super::SavedFile]) -> Vec<(Attachment, Handle)> {
    saved
        .iter()
        // Older drafts lack the marker. Keep their bounded thumbnails.
        .filter(|entry| entry.video_preview != Some(false))
        .map(|entry| &entry.file)
        .filter(|file| file.media_type == "image/jpeg")
        .filter_map(|file| {
            let expected = dimensions(&file.name)?;
            let bytes = file.data(directory).ok()?;
            let (w, h) = image::ImageReader::with_format(
                std::io::Cursor::new(&bytes),
                image::ImageFormat::Jpeg,
            )
            .into_dimensions()
            .ok()?;
            ((w, h) == expected).then(|| (file.clone(), Handle::from_bytes(bytes)))
        })
        .collect()
}
