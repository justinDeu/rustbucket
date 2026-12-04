//! Images in a session: taking them in, and what a request does with them.
//!
//! Ingest decodes what a user pasted or a tool returned, shrinks it to what
//! the provider takes (longest side and byte target, see
//! [`ImageLimits`]), and stores the result in the session's blob store. The
//! original is kept beside it and never sent. The transcript holds an
//! [`ImageRef`] and nothing else.
//!
//! Before each request [`prepare_messages`] makes the history something the
//! model can take. A model without vision gets a line of text in place of
//! each image, so switching to one mid-session keeps working. When the
//! history holds more images than the provider allows, the oldest become
//! placeholders in one batch, so the prompt cache rebuilds once per batch
//! and not on every new image.

mod convert;

pub use convert::{
    CONVERT_TIMEOUT, ConvertError, Converted, ConvertedFrom, ImageConverter, ImageHelper,
    InlineConverter, MAX_INPUT_BYTES, ProcessConverter, convert as convert_inline, run_converter,
};

use crate::session::blobs::BlobStore;
use rb_providers::{ImageBytes, ProviderMessage};
use rb_schema::model::ImageLimits;
use rb_schema::transcript::{ContentBlock, ImageOriginal, ImageRef};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

/// Longest name an image keeps.
const MAX_NAME_CHARS: usize = 200;

/// Why an image could not be taken in.
#[derive(Debug)]
pub enum ImageError {
    /// The bytes are not a PNG, JPEG, GIF or WebP.
    Unsupported,
    /// The bytes claim to be one and are not, or are too large to decode.
    Undecodable(String),
    /// The converter could not run, or was stopped by a limit. Says why.
    Converter(String),
    /// The blob store could not be written or read.
    Store(std::io::Error),
    /// A picture the session was to hold again is not in its store.
    Missing(String),
}

impl From<ConvertError> for ImageError {
    fn from(error: ConvertError) -> Self {
        match error {
            ConvertError::Unsupported => Self::Unsupported,
            ConvertError::Undecodable(why) => Self::Undecodable(why),
            ConvertError::Helper(why) => Self::Converter(why),
        }
    }
}

impl std::fmt::Display for ImageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported => f.write_str("not a PNG, JPEG, GIF or WebP image"),
            Self::Undecodable(why) => write!(f, "the image could not be read: {why}"),
            Self::Converter(why) => write!(f, "the image could not be converted: {why}"),
            Self::Store(e) => write!(f, "the image could not be stored: {e}"),
            Self::Missing(name) => write!(f, "{name} is not stored in this session"),
        }
    }
}

impl std::error::Error for ImageError {}

/// What a session needs to take an image in: its blob store, what its
/// provider takes and the converter that makes the one from the other.
#[derive(Clone, Debug)]
pub struct ImageIngest {
    pub store: BlobStore,
    pub limits: ImageLimits,
    /// Without one every image is refused: decoding it is not safe to do in
    /// this process (see the converter's module notes).
    pub converter: Option<Arc<dyn ImageConverter>>,
    /// Where a process the converter starts begins: the session's directory.
    pub cwd: PathBuf,
}

impl ImageIngest {
    /// Store `data` as an image named `name`: downsized when it is over the
    /// limits, with the original kept.
    pub async fn ingest(&self, name: Option<&str>, data: &[u8]) -> Result<ImageRef, ImageError> {
        let converter = self.converter.as_ref().ok_or_else(|| {
            ImageError::Converter("this daemon has no image converter".to_string())
        })?;
        let converted = converter.convert(&self.cwd, data, &self.limits).await?;
        let store = self.store.clone();
        let data = data.to_vec();
        let name = name.map(clean_name).filter(|name| !name.is_empty());
        tokio::task::spawn_blocking(move || {
            let hash = store.put(&converted.bytes).map_err(ImageError::Store)?;
            let original = match &converted.original {
                Some(original) => Some(ImageOriginal {
                    hash: store.put(&data).map_err(ImageError::Store)?,
                    media_type: original.media_type.clone(),
                    bytes: data.len() as u64,
                    width: original.width,
                    height: original.height,
                }),
                None => None,
            };
            Ok(ImageRef {
                hash,
                media_type: converted.media_type,
                bytes: converted.bytes.len() as u64,
                width: converted.width,
                height: converted.height,
                name,
                original,
            })
        })
        .await
        .map_err(|e| ImageError::Converter(format!("storing the image failed ({e})")))?
    }

    /// Take a picture the session stored already back into a message, such as
    /// a client putting a rewound prompt back. `claimed` is what the client
    /// was told about it. The reference is rebuilt from the stored bytes, so a
    /// client cannot name a media type or a size the bytes do not have. An
    /// original the store lacks is dropped. Blocking: it reads the blob.
    pub fn adopt(&self, claimed: &ImageRef) -> Result<ImageRef, ImageError> {
        let data = self.store.get(&claimed.hash).map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                ImageError::Missing(claimed.label().to_string())
            } else {
                ImageError::Store(e)
            }
        })?;
        // The header only: what the store holds went through the converter
        // when it was put there.
        let (media, width, height) = convert::inspect(&data)?;
        let original = claimed
            .original
            .as_ref()
            .filter(|original| self.store.contains(&original.hash))
            .cloned();
        Ok(ImageRef {
            hash: claimed.hash.clone(),
            media_type: media.to_string(),
            bytes: data.len() as u64,
            width,
            height,
            name: claimed
                .name
                .as_deref()
                .map(clean_name)
                .filter(|name| !name.is_empty()),
            original,
        })
    }
}

/// A name a model reads in a line of text: no control characters, no line
/// breaks, bounded.
pub fn clean_name(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    cleaned.trim().chars().take(MAX_NAME_CHARS).collect()
}

// ---- the request ------------------------------------------------------------

/// What a request does with the images in its history.
#[derive(Clone, Copy, Debug)]
pub struct ImagePolicy {
    /// The model takes images. Unknown models are assumed to.
    pub vision: bool,
    pub limits: ImageLimits,
}

impl Default for ImagePolicy {
    fn default() -> Self {
        Self {
            vision: true,
            limits: ImageLimits::DEFAULT,
        }
    }
}

/// How many of the oldest of `sizes` (bytes of each image, oldest first) to
/// replace. A pure function of the history, so the same history sends the
/// same bytes on every request. The count grows in steps of a quarter of
/// the limit: the prompt cache is rebuilt once per step, not per image.
pub fn plan_drops(sizes: &[u64], limits: &ImageLimits) -> usize {
    let count = sizes.len();
    let step = (limits.max_images / 4).max(1);
    let mut drop = 0;
    if count > limits.max_images {
        drop = (count - limits.max_images).div_ceil(step) * step;
    }
    let mut kept: u64 = sizes[drop.min(count)..].iter().sum();
    while kept > limits.max_total_bytes && drop < count {
        let next = (drop + step).min(count);
        kept -= sizes[drop..next].iter().sum::<u64>();
        drop = next;
    }
    drop.min(count)
}

/// The line that stands in for an image the model is not sent.
pub fn placeholder(image: &ImageRef, why: &str) -> String {
    format!("[Image omitted: {}. {why}]", image.describe())
}

const NO_VISION: &str = "This model cannot read images.";
const TOO_MANY: &str = "Older images are left out to stay under the provider's limit.";

/// Make the images of `messages` something the model can take, in place.
pub fn prepare_messages(messages: &mut [ProviderMessage], policy: &ImagePolicy) {
    // Oldest first, in transcript order.
    let mut sizes = Vec::new();
    for message in messages.iter() {
        for block in &message.content {
            match block {
                ContentBlock::Image(image) => sizes.push(image.bytes),
                ContentBlock::ToolResult {
                    images,
                    cleared_at: None,
                    ..
                } => sizes.extend(images.iter().map(|image| image.bytes)),
                _ => {}
            }
        }
    }
    if sizes.is_empty() {
        // A cleared result's images go with its text.
        strip_cleared_result_images(messages);
        return;
    }
    let (drop, why) = if policy.vision {
        (plan_drops(&sizes, &policy.limits), TOO_MANY)
    } else {
        (sizes.len(), NO_VISION)
    };
    let mut seen = 0usize;
    for message in messages.iter_mut() {
        for block in &mut message.content {
            match block {
                ContentBlock::Image(image) => {
                    let replacement = (seen < drop).then(|| placeholder(image, why));
                    if let Some(text) = replacement {
                        *block = ContentBlock::Text { text };
                    }
                    seen += 1;
                }
                ContentBlock::ToolResult {
                    output,
                    images,
                    cleared_at,
                    ..
                } => {
                    if cleared_at.is_some() {
                        images.clear();
                        continue;
                    }
                    let mut kept = Vec::new();
                    for image in images.drain(..) {
                        if seen < drop {
                            output.push('\n');
                            output.push_str(&placeholder(&image, why));
                        } else {
                            kept.push(image);
                        }
                        seen += 1;
                    }
                    *images = kept;
                }
                _ => {}
            }
        }
    }
}

fn strip_cleared_result_images(messages: &mut [ProviderMessage]) {
    for block in messages.iter_mut().flat_map(|m| m.content.iter_mut()) {
        if let ContentBlock::ToolResult {
            images,
            cleared_at: Some(_),
            ..
        } = block
        {
            images.clear();
        }
    }
}

/// Every image `messages` still carries, oldest first, once each.
pub fn image_refs(messages: &[ProviderMessage]) -> Vec<ImageRef> {
    let mut refs: Vec<ImageRef> = Vec::new();
    for block in messages.iter().flat_map(|m| m.content.iter()) {
        let found: &[ImageRef] = match block {
            ContentBlock::Image(image) => std::slice::from_ref(image),
            ContentBlock::ToolResult { images, .. } => images,
            _ => continue,
        };
        for image in found {
            if !refs.iter().any(|seen| seen.hash == image.hash) {
                refs.push(image.clone());
            }
        }
    }
    refs
}

/// The pictures a message attaches, in order. A tool result's are its own.
pub fn attached_images(content: &[ContentBlock]) -> Vec<ImageRef> {
    content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::Image(image) => Some(image.clone()),
            _ => None,
        })
        .collect()
}

/// The hash of every blob a transcript refers to: its images and their
/// originals, once each.
pub fn blob_hashes(messages: &[rb_schema::transcript::TranscriptMessage]) -> Vec<String> {
    let mut hashes: Vec<String> = Vec::new();
    let mut add = |image: &ImageRef| {
        for hash in std::iter::once(&image.hash).chain(image.original.iter().map(|o| &o.hash)) {
            if !hashes.contains(hash) {
                hashes.push(hash.clone());
            }
        }
    };
    for block in messages.iter().flat_map(|m| m.content.iter()) {
        match block {
            ContentBlock::Image(image) => add(image),
            ContentBlock::ToolResult { images, .. } => images.iter().for_each(&mut add),
            _ => {}
        }
    }
    hashes
}

/// Read the bytes of `refs` from `store`. Blocking. An image whose blob is
/// gone is left out, and the driver sends a line of text for it.
pub fn load_bytes(refs: &[ImageRef], store: &BlobStore) -> ImageBytes {
    let mut bytes: HashMap<String, Arc<Vec<u8>>> = HashMap::new();
    for image in refs {
        match store.get(&image.hash) {
            Ok(data) => {
                bytes.insert(image.hash.clone(), Arc::new(data));
            }
            Err(e) => tracing::warn!(hash = %image.hash, "image blob unreadable: {e}"),
        }
    }
    ImageBytes::new(bytes)
}

/// Estimated tokens an image costs, as Anthropic counts them
/// (`width * height / 750`, at most about 1600 at the edges we send).
pub fn image_tokens(image: &ImageRef) -> u32 {
    let pixels = u64::from(image.width) * u64::from(image.height);
    u32::try_from((pixels / 750).clamp(85, 1600)).unwrap_or(1600)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rb_schema::transcript::Role;

    use super::convert::fixtures::{noisy, png_bytes};
    use image::{DynamicImage, GenericImageView};

    fn ingest(dir: &std::path::Path, limits: ImageLimits) -> ImageIngest {
        ImageIngest {
            store: BlobStore::new(dir.join("blobs")),
            limits,
            converter: Some(Arc::new(InlineConverter)),
            cwd: dir.to_path_buf(),
        }
    }

    #[tokio::test]
    async fn a_small_image_passes_through_with_its_own_hash() {
        let dir = tempfile::tempdir().unwrap();
        let data = png_bytes(&DynamicImage::ImageRgb8(image::RgbImage::new(32, 16)));
        let image = ingest(dir.path(), ImageLimits::DEFAULT)
            .ingest(Some("Image #1"), &data)
            .await
            .unwrap();
        assert_eq!(image.hash, BlobStore::hash_of(&data));
        assert_eq!((image.width, image.height), (32, 16));
        assert_eq!(image.media_type, "image/png");
        assert_eq!(image.name.as_deref(), Some("Image #1"));
        assert!(image.original.is_none());
    }

    #[tokio::test]
    async fn a_large_image_is_stored_downscaled_with_the_original_beside_it() {
        let dir = tempfile::tempdir().unwrap();
        let limits = ImageLimits {
            max_edge: 200,
            ..ImageLimits::DEFAULT
        };
        let data = png_bytes(&noisy(400, 300));
        let ingest = ingest(dir.path(), limits);
        let image = ingest.ingest(None, &data).await.unwrap();
        assert_eq!((image.width, image.height), (200, 150));
        let original = image.original.as_ref().expect("the original is kept");
        assert_eq!((original.width, original.height), (400, 300));
        assert_eq!(original.hash, BlobStore::hash_of(&data));
        assert_eq!(ingest.store.get(&original.hash).unwrap(), data);
        let sent = ingest.store.get(&image.hash).unwrap();
        assert_eq!(sent.len() as u64, image.bytes);
        assert_eq!(
            image::load_from_memory(&sent).unwrap().dimensions(),
            (200, 150)
        );
    }

    #[tokio::test]
    async fn the_same_image_twice_is_one_blob() {
        let dir = tempfile::tempdir().unwrap();
        let data = png_bytes(&DynamicImage::ImageRgb8(image::RgbImage::new(8, 8)));
        let ingest = ingest(dir.path(), ImageLimits::DEFAULT);
        let first = ingest.ingest(Some("a"), &data).await.unwrap();
        let second = ingest.ingest(Some("b"), &data).await.unwrap();
        assert_eq!(first.hash, second.hash);
        assert_eq!(std::fs::read_dir(ingest.store.dir()).unwrap().count(), 1);
    }

    #[tokio::test]
    async fn bytes_that_are_not_an_image_are_refused_and_nothing_is_stored() {
        let dir = tempfile::tempdir().unwrap();
        let ingest = ingest(dir.path(), ImageLimits::DEFAULT);
        assert!(matches!(
            ingest.ingest(None, b"hello world, not a picture").await,
            Err(ImageError::Unsupported)
        ));
        assert!(!ingest.store.dir().exists());
    }

    /// A picture whose header is good and whose body is cut goes nowhere: a
    /// provider would refuse it, and it would stay in the history to be
    /// refused on every later request.
    #[tokio::test]
    async fn a_picture_that_fits_but_does_not_decode_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let ingest = ingest(dir.path(), ImageLimits::DEFAULT);
        let mut cut = png_bytes(&noisy(64, 48));
        cut.truncate(cut.len() / 2);
        assert!(cut.len() < 500 * 1024);
        assert!(matches!(
            ingest.ingest(None, &cut).await,
            Err(ImageError::Undecodable(_))
        ));
        assert!(!ingest.store.dir().exists());
    }

    #[tokio::test]
    async fn without_a_converter_every_image_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let mut ingest = ingest(dir.path(), ImageLimits::DEFAULT);
        ingest.converter = None;
        let data = png_bytes(&DynamicImage::ImageRgb8(image::RgbImage::new(8, 8)));
        let err = ingest.ingest(None, &data).await.unwrap_err();
        assert!(err.to_string().contains("no image converter"), "{err}");
    }

    #[tokio::test]
    async fn a_stored_picture_is_adopted_from_its_bytes_not_from_the_claim() {
        let dir = tempfile::tempdir().unwrap();
        let ingest = ingest(dir.path(), ImageLimits::DEFAULT);
        let data = png_bytes(&DynamicImage::ImageRgb8(image::RgbImage::new(32, 16)));
        let stored = ingest.ingest(Some("Image #1"), &data).await.unwrap();

        let mut claim = stored.clone();
        claim.media_type = "image/jpeg".into();
        claim.width = 9999;
        claim.name = Some("Image #3".into());
        claim.original = Some(rb_schema::transcript::ImageOriginal {
            hash: "b".repeat(64),
            media_type: "image/png".into(),
            bytes: 1,
            width: 1,
            height: 1,
        });
        let adopted = ingest.adopt(&claim).unwrap();
        assert_eq!(adopted.media_type, "image/png");
        assert_eq!((adopted.width, adopted.height), (32, 16));
        assert_eq!(
            adopted.name.as_deref(),
            Some("Image #3"),
            "the name is the client's"
        );
        assert!(
            adopted.original.is_none(),
            "an original the store lacks is dropped"
        );

        let mut gone = stored.clone();
        gone.hash = "c".repeat(64);
        assert!(matches!(ingest.adopt(&gone), Err(ImageError::Missing(_))));
        let mut escape = stored;
        escape.hash = "../../etc/passwd".into();
        assert!(ingest.adopt(&escape).is_err());
    }

    #[test]
    fn a_name_loses_control_characters_and_is_bounded() {
        assert_eq!(clean_name("a\nb\tc"), "a b c");
        assert_eq!(clean_name(&"x".repeat(500)).len(), MAX_NAME_CHARS);
    }

    #[test]
    fn drops_come_in_batches_and_depend_only_on_the_history() {
        let limits = ImageLimits {
            max_images: 8,
            ..ImageLimits::DEFAULT
        };
        let sizes = |n: usize| vec![10u64; n];
        assert_eq!(plan_drops(&sizes(8), &limits), 0);
        // Over the limit by one: a whole step of two goes.
        assert_eq!(plan_drops(&sizes(9), &limits), 2);
        assert_eq!(plan_drops(&sizes(10), &limits), 2);
        assert_eq!(plan_drops(&sizes(11), &limits), 4);
        assert_eq!(
            plan_drops(&sizes(11), &limits),
            4,
            "the same history, the same cut"
        );
    }

    #[test]
    fn drops_also_follow_the_byte_budget() {
        let limits = ImageLimits {
            max_images: 100,
            max_total_bytes: 100,
            ..ImageLimits::DEFAULT
        };
        let drop = plan_drops(&[60, 60, 60, 60], &limits);
        assert!(drop >= 3, "{drop}");
    }

    fn image_ref(name: &str, bytes: u64) -> ImageRef {
        ImageRef {
            hash: "a".repeat(64),
            media_type: "image/png".into(),
            bytes,
            width: 10,
            height: 10,
            name: Some(name.into()),
            original: None,
        }
    }

    fn user_with(images: Vec<ImageRef>) -> ProviderMessage {
        let mut content: Vec<ContentBlock> = images.into_iter().map(ContentBlock::Image).collect();
        content.push(ContentBlock::Text {
            text: "look".into(),
        });
        ProviderMessage {
            role: Role::User,
            content,
        }
    }

    #[test]
    fn a_model_without_vision_gets_a_line_for_each_image() {
        let mut messages = vec![
            user_with(vec![image_ref("Image #1", 5)]),
            ProviderMessage {
                role: Role::Tool,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: "c1".into(),
                    output: "[image file a.png]".into(),
                    is_error: false,
                    tool_name: None,
                    input: None,
                    display: None,
                    modified_by: Vec::new(),
                    cleared_at: None,
                    images: vec![image_ref("a.png", 5)],
                }],
            },
        ];
        let policy = ImagePolicy {
            vision: false,
            ..ImagePolicy::default()
        };
        prepare_messages(&mut messages, &policy);
        let ContentBlock::Text { text } = &messages[0].content[0] else {
            panic!("the image became text");
        };
        assert!(
            text.starts_with("[Image omitted: Image #1 (10x10 png"),
            "{text}"
        );
        assert!(text.contains("cannot read images"));
        let ContentBlock::ToolResult { output, images, .. } = &messages[1].content[0] else {
            panic!("a result");
        };
        assert!(images.is_empty());
        assert!(output.contains("[Image omitted: a.png"), "{output}");
    }

    #[test]
    fn the_oldest_images_become_placeholders_past_the_limit() {
        let limits = ImageLimits {
            max_images: 4,
            ..ImageLimits::DEFAULT
        };
        let mut messages: Vec<ProviderMessage> = (1..=5)
            .map(|n| user_with(vec![image_ref(&format!("Image #{n}"), 5)]))
            .collect();
        prepare_messages(
            &mut messages,
            &ImagePolicy {
                vision: true,
                limits,
            },
        );
        let kinds: Vec<bool> = messages
            .iter()
            .map(|m| matches!(m.content[0], ContentBlock::Image(_)))
            .collect();
        assert_eq!(kinds, [false, true, true, true, true]);
    }

    #[test]
    fn a_cleared_result_sends_no_images() {
        let mut messages = vec![ProviderMessage {
            role: Role::Tool,
            content: vec![ContentBlock::ToolResult {
                tool_use_id: "c1".into(),
                output: "x".into(),
                is_error: false,
                tool_name: None,
                input: None,
                display: None,
                modified_by: Vec::new(),
                cleared_at: Some(1),
                images: vec![image_ref("a.png", 5)],
            }],
        }];
        prepare_messages(&mut messages, &ImagePolicy::default());
        let ContentBlock::ToolResult { images, output, .. } = &messages[0].content[0] else {
            panic!("a result");
        };
        assert!(images.is_empty());
        assert_eq!(output, "x");
    }

    #[test]
    fn the_bytes_of_the_remaining_images_are_loaded_once_each() {
        let dir = tempfile::tempdir().unwrap();
        let store = BlobStore::new(dir.path().join("blobs"));
        let hash = store.put(b"pixels").unwrap();
        let mut image = image_ref("Image #1", 6);
        image.hash = hash.clone();
        let messages = vec![user_with(vec![image.clone(), image])];
        let refs = image_refs(&messages);
        assert_eq!(refs.len(), 1, "one entry per distinct blob");
        let loaded = load_bytes(&refs, &store);
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded.get(&hash), Some(&b"pixels"[..]));
    }
}
