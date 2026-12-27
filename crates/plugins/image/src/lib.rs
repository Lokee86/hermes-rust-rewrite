//! Vendor request shape for image generation: an OpenAI-compatible chat completions request
//! that asks for image output, and reading the generated image out of the reply. The host
//! owns route selection, credentials, approval, attachment capture and delivery; this crate
//! only builds the request and parses the reply.
use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::{Value, json};

/// One generated image: inline bytes, or a link the host fetches as a public address.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Image {
    Inline(Vec<u8>),
    Link(String),
}

/// Build the image request body for one model and prompt.
pub fn request(model: &str, prompt: &str) -> Value {
    json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "modalities": ["image", "text"],
        "stream": false,
    })
}

/// Read the generated image from a chat completions reply: `choices[0].message.images[].image_url.url`,
/// or an image part inside `choices[0].message.content`. A `data:` URL is decoded here; an https
/// link is returned for the host to fetch.
pub fn image(reply: &Value) -> Result<Image, String> {
    let message = &reply["choices"][0]["message"];
    let link = message["images"]
        .as_array()
        .and_then(|images| images.first())
        .and_then(|image| image.pointer("/image_url/url").and_then(Value::as_str))
        .or_else(|| {
            message["content"]
                .as_array()
                .and_then(|parts| parts.iter().find_map(|part| part.pointer("/image_url/url").and_then(Value::as_str)))
        })
        .ok_or_else(|| "The image model returned no image (it may have declined the prompt)".to_owned())?;
    if let Some((_, data)) = link.split_once("base64,") {
        let bytes = STANDARD
            .decode(data.trim())
            .map_err(|_| "The image model returned invalid image data".to_owned())?;
        if bytes.is_empty() {
            return Err("The image model returned no image data".to_owned());
        }
        return Ok(Image::Inline(bytes));
    }
    if !link.starts_with("https://") {
        return Err("The image model returned an unusable image link".to_owned());
    }
    Ok(Image::Link(link.to_owned()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_asks_for_image_output_without_streaming() {
        let body = request("image-model", "a lighthouse");
        assert_eq!(body["model"], "image-model");
        assert_eq!(body["messages"][0]["role"], "user");
        assert_eq!(body["messages"][0]["content"], "a lighthouse");
        assert_eq!(body["modalities"], json!(["image", "text"]));
        assert_eq!(body["stream"], false);
    }

    #[test]
    fn image_reads_inline_bytes_from_images_or_content_parts() {
        let bytes = b"\x89PNG\r\n\x1a\nfixture";
        let encoded = STANDARD.encode(bytes);
        let url = format!("data:image/png;base64,{encoded}");
        let listed = json!({"choices": [{"message": {"images": [{"image_url": {"url": url}}]}}]});
        assert_eq!(image(&listed), Ok(Image::Inline(bytes.to_vec())));
        let content = json!({"choices": [{"message": {"content": [{"type": "text", "text": "here"}, {"image_url": {"url": url}}]}}]});
        assert_eq!(image(&content), Ok(Image::Inline(bytes.to_vec())));
    }

    #[test]
    fn image_returns_an_https_link_for_the_host_to_fetch() {
        let linked = json!({"choices": [{"message": {"images": [{"image_url": {"url": "https://cdn.example/image.png"}}]}}]});
        assert_eq!(image(&linked), Ok(Image::Link("https://cdn.example/image.png".into())));
    }

    #[test]
    fn image_refuses_missing_declined_cleartext_and_malformed_images() {
        let empty = json!({"choices": [{"message": {"content": "I cannot draw that."}}]});
        assert!(image(&empty).unwrap_err().contains("returned no image"));
        let cleartext = json!({"choices": [{"message": {"images": [{"image_url": {"url": "http://cdn.example/image.png"}}]}}]});
        assert!(image(&cleartext).unwrap_err().contains("unusable image link"));
        let malformed = json!({"choices": [{"message": {"images": [{"image_url": {"url": "data:image/png;base64,***"}}]}}]});
        assert!(image(&malformed).unwrap_err().contains("invalid image data"));
        let blank = json!({"choices": [{"message": {"images": [{"image_url": {"url": "data:image/png;base64, "}}]}}]});
        assert!(image(&blank).unwrap_err().contains("no image data"));
    }
}
