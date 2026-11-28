//! `image.compress`: smaller files by quality (percent) or by a target size (percent of the original).

use image::RgbaImage;
use sundry_core::{
    Category, Data, Error, Input, InputKind, Item, Job, Media, Output, ParamSpec, Params, Result,
    Tool, ToolInfo,
};

use crate::codec::{self, OutFormat};
use crate::map_items;
use crate::plan;

pub struct Compress;

const MODES: &[&str] = &["quality", "size"];

/// What the result has to satisfy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goal {
    /// Encode once with this quality, 1-100 %.
    Quality(u8),
    /// Be at most this share of the original file, 1-99 %: the best quality that fits is searched.
    Size(u8),
}

/// Formats this tool can write: JPEG, WebP and AVIF are lossy, PNG is only optimised without loss.
fn supported(format: OutFormat) -> bool {
    match format {
        OutFormat::Jpeg | OutFormat::WebP | OutFormat::Png => true,
        #[cfg(feature = "avif")]
        OutFormat::Avif => true,
        _ => false,
    }
}

fn format_ids() -> Vec<&'static str> {
    let mut ids = vec!["keep", "jpeg", "webp"];
    #[cfg(feature = "avif")]
    ids.push("avif");
    ids.push("png");
    ids
}

/// An integer parameter clamped to 1..=`max`.
fn percent(params: &Params, name: &str, max: i64) -> Result<u8> {
    Ok(u8::try_from(params.get_int(name)?.clamp(1, max)).unwrap_or(1))
}

/// Settings checked and parsed once per run.
struct Settings {
    goal: Goal,
    /// `None` keeps the format of each input file.
    format: Option<OutFormat>,
    background: [u8; 4],
}

impl Settings {
    fn from_params(params: &Params) -> Result<Self> {
        let invalid = |name: &str, reason: &str| Error::InvalidParam {
            name: name.into(),
            reason: reason.into(),
        };
        let goal = match params.get_text("mode")? {
            "quality" => Goal::Quality(percent(params, "quality", 100)?),
            "size" => Goal::Size(percent(params, "size_percent", 99)?),
            _ => return Err(invalid("mode", "unknown")),
        };
        let format = match params.get_text("format")? {
            "keep" => None,
            id => Some(
                OutFormat::parse(id)
                    .filter(|&f| supported(f))
                    .ok_or_else(|| invalid("format", "unknown"))?,
            ),
        };
        Ok(Self { goal, format, background: plan::parse_color(params.get_text("background")?)? })
    }

    fn process(&self, item: &Item, job: &Job) -> Result<Item> {
        let Data::Bytes(bytes) = &item.data else {
            return Err(Error::InvalidInput("expected an image file".to_owned()));
        };
        let decoded = codec::decode(bytes)?;
        let format = match self.format {
            Some(format) => format,
            None => decoded
                .format
                .and_then(OutFormat::from_image_format)
                .filter(|&f| supported(f))
                .ok_or_else(|| {
                    Error::Unsupported(format!(
                        "{} cannot be compressed in its own format, choose JPEG, WebP, AVIF or PNG as the output format",
                        codec::format_name(decoded.format)
                    ))
                })?,
        };
        let original = bytes.len();
        let data = match format {
            OutFormat::Png => compress_png(decoded.image, original, self.goal)?,
            _ => compress_lossy(&decoded.image, format, original, self.goal, self.background, job)?,
        };
        Ok(Item::bytes(data).named(codec::output_name(item.name.as_deref(), format)))
    }
}

/// `size` as a whole percent of `original`, rounded up.
fn percent_of(size: usize, original: usize) -> u64 {
    (size as u64 * 100).div_ceil((original as u64).max(1))
}

/// Largest size in bytes the result may have for a size goal.
fn limit_of(original: usize, percent: u8) -> u64 {
    original as u64 * u64::from(percent) / 100
}

/// PNG is lossless: the quality is ignored, only a size goal can still fail.
fn compress_png(image: RgbaImage, original: usize, goal: Goal) -> Result<Vec<u8>> {
    let plain = codec::encode(image, OutFormat::Png, 100, [0; 4])?;
    let optimized = oxipng::optimize_from_memory(&plain, &oxipng::Options::default())
        .map_err(|e| Error::Processing(format!("cannot optimize the PNG: {e}")))?;
    let data = if optimized.len() <= plain.len() { optimized } else { plain };
    if let Goal::Size(percent) = goal
        && data.len() as u64 > limit_of(original, percent)
    {
        return Err(Error::Processing(format!(
            "PNG is lossless: the smallest result is {}% of the original, the target is {percent}%; \
             choose JPEG or AVIF to go lower",
            percent_of(data.len(), original)
        )));
    }
    Ok(data)
}

/// One lossy encoding at `quality` (WebP goes through libwebp, the rest through `codec::encode`).
fn encode_at(
    image: &RgbaImage,
    format: OutFormat,
    quality: u8,
    background: [u8; 4],
) -> Result<Vec<u8>> {
    match format {
        OutFormat::WebP => codec::encode_webp_lossy(image, quality),
        _ => codec::encode(image.clone(), format, quality, background),
    }
}

/// JPEG, WebP and AVIF: one pass for a quality goal, a search for the best quality that fits for a size goal.
fn compress_lossy(
    image: &RgbaImage,
    format: OutFormat,
    original: usize,
    goal: Goal,
    background: [u8; 4],
    job: &Job,
) -> Result<Vec<u8>> {
    let percent = match goal {
        Goal::Quality(quality) => {
            return encode_at(image, format, quality, background);
        }
        Goal::Size(percent) => percent,
    };
    let limit = limit_of(original, percent);
    // Binary search: the file size grows with the quality, at most 7 encodings.
    let (mut low, mut high) = (1u8, 100u8);
    let mut best: Option<Vec<u8>> = None;
    let mut smallest = 0usize;
    while low <= high {
        job.check_cancelled()?;
        let quality = low + (high - low) / 2;
        let data = encode_at(image, format, quality, background)?;
        if data.len() as u64 <= limit {
            best = Some(data);
            low = quality + 1;
        } else {
            smallest = data.len();
            high = quality - 1;
        }
    }
    // Without a fitting result the last probe was quality 1, the smallest the encoder gives.
    best.ok_or_else(|| {
        Error::Processing(format!(
            "cannot reach {percent}% of the original size: the smallest result is {}%",
            percent_of(smallest, original)
        ))
    })
}

impl Tool for Compress {
    fn info(&self) -> ToolInfo {
        ToolInfo::new(
            "image.compress",
            Category::Image,
            "Compress image",
            "Makes image files smaller: set the quality in percent, or the size as a percent of \
             the original file. JPEG, WebP and AVIF are lossy, PNG is only optimised without loss. \
             Metadata is dropped and animations keep only their first frame.",
        )
        .with_input(InputKind::Files)
        .with_media(Media::Image)
        .per_file()
    }

    fn params(&self) -> Vec<ParamSpec> {
        vec![
            ParamSpec::choice("mode", MODES, "quality"),
            ParamSpec::int_range("quality", 80, 1, 100)
                .show_when("mode", &["quality"])
                .show_when("format", &["keep", "jpeg", "webp", "avif"]),
            ParamSpec::int_range("size_percent", 50, 1, 99).show_when("mode", &["size"]),
            ParamSpec::choice("format", &format_ids(), "keep"),
            ParamSpec::text("background", "white").show_when("format", &["jpeg"]),
        ]
    }

    fn run(&self, input: &Input, params: &Params, job: &Job) -> Result<Output> {
        let settings = Settings::from_params(params)?;
        map_items(input, job, |item| settings.process(item, job))
    }
}

#[cfg(test)]
mod tests {
    use image::{Rgba, RgbaImage};
    use sundry_core::registry::Registry;

    use super::*;

    fn registry() -> Registry {
        let mut registry = Registry::new();
        registry.register(Compress).unwrap();
        registry
    }

    fn pixels(width: u32, height: u32, alpha: u8) -> RgbaImage {
        RgbaImage::from_fn(width, height, |x, y| {
            let noise = (x * 31 + y * 17 + x * y) % 256;
            Rgba([(x % 256) as u8, (y % 256) as u8, noise as u8, alpha])
        })
    }

    fn picture_as(format: OutFormat, size: u32, alpha: u8, name: &str) -> Item {
        let bytes = codec::encode(pixels(size, size, alpha), format, 95, [0; 4]);
        Item::bytes(bytes.unwrap()).named(name)
    }

    fn compress(params: Params, input: Input) -> Result<Output> {
        registry().run("image.compress", &input, &params, &Job::new())
    }

    fn compress_one(params: Params, item: Item) -> Result<Item> {
        Ok(compress(params, Input::single(item))?.items.into_iter().next().unwrap())
    }

    fn len(item: &Item) -> usize {
        item.data.as_bytes().len()
    }

    #[test]
    fn the_default_settings_are_valid() {
        let out = compress_one(Params::new(), picture_as(OutFormat::Jpeg, 48, 255, "dir/a.JPG"));
        let out = out.unwrap();
        assert_eq!(out.name.as_deref(), Some("a.jpg"));
        let (w, h, format) = codec::probe(out.data.as_bytes()).unwrap();
        assert_eq!((w, h, format), (48, 48, Some(image::ImageFormat::Jpeg)));
    }

    #[test]
    fn a_lower_quality_gives_a_smaller_file() {
        let size = |quality: i64| {
            let params = Params::new().with("quality", quality);
            len(&compress_one(params, picture_as(OutFormat::Jpeg, 96, 255, "a.jpg")).unwrap())
        };
        assert!(size(10) < size(95));
    }

    #[test]
    fn a_size_goal_is_met_with_the_best_quality_that_fits() {
        let source = picture_as(OutFormat::Png, 128, 255, "a.png");
        let original = len(&source);
        let size = |percent: i64| {
            let params = Params::new()
                .with("mode", "size")
                .with("size_percent", percent)
                .with("format", "jpeg");
            let out = compress_one(params, source.clone()).unwrap();
            assert_eq!(out.name.as_deref(), Some("a.jpg"));
            len(&out)
        };
        let (small, big) = (size(25), size(60));
        assert!(small as u64 <= original as u64 * 25 / 100, "{small} of {original}");
        assert!(big as u64 <= original as u64 * 60 / 100, "{big} of {original}");
        assert!(small <= big);
    }

    #[test]
    fn an_unreachable_size_goal_is_an_error() {
        let params = Params::new().with("mode", "size").with("size_percent", 1);
        let err = compress_one(params, picture_as(OutFormat::Jpeg, 64, 255, "tiny.jpg"));
        let text = err.unwrap_err().to_string();
        assert!(text.starts_with("tiny.jpg: ") && text.contains("cannot reach 1%"), "{text}");
    }

    #[test]
    fn png_is_optimised_without_loss() {
        for alpha in [255, 128] {
            let source = pixels(32, 32, alpha);
            let item = picture_as(OutFormat::Png, 32, alpha, "a.png");
            let out = compress_one(Params::new().with("quality", 5), item).unwrap();
            assert_eq!(out.name.as_deref(), Some("a.png"));
            assert_eq!(codec::decode(out.data.as_bytes()).unwrap().image, source, "{alpha}");
        }
    }

    #[test]
    fn png_cannot_reach_a_small_size_goal() {
        let params = Params::new().with("mode", "size").with("size_percent", 1);
        let err = compress_one(params, picture_as(OutFormat::Png, 64, 255, "a.png")).unwrap_err();
        let text = err.to_string();
        assert!(text.starts_with("a.png: ") && text.contains("PNG is lossless"), "{text}");
    }

    #[test]
    fn formats_that_cannot_be_kept_need_another_output_format() {
        let item = picture_as(OutFormat::Bmp, 16, 255, "a.bmp");
        let err = compress_one(Params::new(), item.clone()).unwrap_err();
        let text = err.to_string();
        assert!(text.starts_with("a.bmp: ") && text.contains("cannot be compressed"), "{text}");
        let out = compress_one(Params::new().with("format", "jpeg"), item).unwrap();
        assert_eq!(out.name.as_deref(), Some("a.jpg"));
    }

    #[test]
    fn webp_is_lossy_and_keeps_transparency() {
        let size = |quality: i64| {
            let params = Params::new().with("format", "webp").with("quality", quality);
            len(&compress_one(params, picture_as(OutFormat::Png, 96, 255, "a.png")).unwrap())
        };
        assert!(size(10) < size(95));

        let item = picture_as(OutFormat::Png, 32, 128, "a.png");
        let out = compress_one(Params::new().with("format", "webp"), item).unwrap();
        assert_eq!(out.name.as_deref(), Some("a.webp"));
        let (w, h, format) = codec::probe(out.data.as_bytes()).unwrap();
        assert_eq!((w, h, format), (32, 32, Some(image::ImageFormat::WebP)));
        let back = codec::decode(out.data.as_bytes()).unwrap().image;
        assert!(back.pixels().all(|p| p.0[3] > 100 && p.0[3] < 156));
    }

    #[test]
    fn a_webp_input_is_compressed_in_its_own_format() {
        let item = picture_as(OutFormat::WebP, 64, 255, "a.webp");
        let out = compress_one(Params::new().with("quality", 30), item.clone()).unwrap();
        assert_eq!(out.name.as_deref(), Some("a.webp"));
        // The source is lossless WebP, so lossy WebP is smaller.
        assert!(len(&out) < len(&item));
    }

    #[test]
    fn webp_has_a_side_limit() {
        let wide = RgbaImage::from_pixel(16_384, 1, Rgba([1, 2, 3, 255]));
        let bytes = codec::encode(wide, OutFormat::Png, 90, [0; 4]).unwrap();
        let params = Params::new().with("format", "webp");
        let err = compress_one(params, Item::bytes(bytes).named("wide.png")).unwrap_err();
        assert!(err.to_string().contains("16383"), "{err}");
    }

    #[cfg(feature = "avif")]
    #[test]
    fn avif_is_written() {
        let item = picture_as(OutFormat::Png, 24, 255, "a.png");
        let out = compress_one(Params::new().with("format", "avif"), item).unwrap();
        assert_eq!(out.name.as_deref(), Some("a.avif"));
        assert_eq!(&out.data.as_bytes()[4..8], b"ftyp");
    }

    #[test]
    fn a_batch_keeps_order_and_names() {
        let input = Input {
            items: vec![
                picture_as(OutFormat::Jpeg, 20, 255, "one.jpg"),
                picture_as(OutFormat::Png, 20, 255, "two.png"),
            ],
        };
        let out = compress(Params::new(), input).unwrap();
        let names: Vec<_> = out.items.iter().map(|i| i.name.clone().unwrap()).collect();
        assert_eq!(names, ["one.jpg", "two.png"]);
    }

    #[test]
    fn bad_input_and_settings_are_errors() {
        let broken = Item::bytes(b"junk".to_vec()).named("broken.jpg");
        let err = compress_one(Params::new(), broken).unwrap_err();
        assert!(err.to_string().starts_with("broken.jpg: "), "{err}");
        let item = picture_as(OutFormat::Jpeg, 8, 255, "a.jpg");
        assert!(compress_one(Params::new().with("mode", "ratio"), item.clone()).is_err());
        assert!(compress_one(Params::new().with("format", "gif"), item).is_err());
    }
}
