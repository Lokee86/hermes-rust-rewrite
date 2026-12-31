//! Convert optional renderer results into gateway contracts.

#[cfg(feature = "image-generation")]
pub(super) fn read_image(
    reply: &serde_json::Value,
) -> Result<mercury_gateway_core::stock_plugins::ImagePluginOutput, String> {
    mercury_image_plugin::image(reply).map(|image| match image {
        mercury_image_plugin::Image::Inline(bytes) => {
            mercury_gateway_core::stock_plugins::ImagePluginOutput::Inline(bytes)
        }
        mercury_image_plugin::Image::Link(link) => {
            mercury_gateway_core::stock_plugins::ImagePluginOutput::Link(link)
        }
    })
}

#[cfg(feature = "document")]
pub(super) fn render_document(
    pdf: &std::path::Path,
    dir: &std::path::Path,
    first_page: u32,
    last_page: u32,
    timeout: std::time::Duration,
) -> Result<
    Vec<mercury_gateway_core::stock_plugins::RenderedPage>,
    mercury_gateway_core::stock_plugins::DocumentRenderError,
> {
    mercury_pdf_plugin::render(pdf, dir, first_page, last_page, timeout)
        .map(|pages| {
            pages
                .into_iter()
                .map(|page| mercury_gateway_core::stock_plugins::RenderedPage {
                    page: page.page,
                    path: page.path,
                })
                .collect()
        })
        .map_err(
            |error| mercury_gateway_core::stock_plugins::DocumentRenderError {
                message: error.message,
            },
        )
}

#[cfg(feature = "image-generation")]
#[test]
fn stock_image_plugin_preserves_inline_bytes_links_and_errors() {
    use mercury_gateway_core::stock_plugins::ImagePluginOutput;
    let reply = |url: &str| serde_json::json!({
        "choices": [{"message": {"images": [{"image_url": {"url": url}}]}}]
    });
    let url = "https://example.org/image.png";
    assert!(matches!(read_image(&reply(url)), Ok(ImagePluginOutput::Link(link)) if link == url));
    assert!(matches!(
        read_image(&reply("data:image/png;base64,AQID")),
        Ok(ImagePluginOutput::Inline(bytes)) if bytes == [1, 2, 3]
    ));
    assert!(read_image(&reply("data:image/png;base64,%%%")).is_err());
}
