//! Lets agents see images: makes them small enough to be cheap.

use crate::{
    Hub,
    db::{Agent, Message, now},
    docker, tools,
};
use anthropic::types::beta::messages::{
    BetaBase64ImageSourceMediaType, BetaContentBlockParam, BetaImageBlockParam, BetaTextBlockParam, BetaToolResultBlockParamContentItem,
};
use anyhow::{Context, Result, bail, ensure};
use base64::{Engine, prelude::BASE64_STANDARD};
use image::{
    DynamicImage, ImageDecoder, ImageFormat, ImageReader, Limits, Rgba, RgbaImage,
    codecs::jpeg::JpegEncoder,
    imageops::{self, FilterType},
};
use serde::Deserialize;
use std::io::Cursor;
use tokio::sync::Semaphore;

/// An image costs one token for every 28 x 28 pixels. All models see images up to this size unchanged.
const PATCH: f64 = 28.0;
const MAX_TOKENS: f64 = 1568.0;
const MAX_EDGE: f64 = 1568.0;
/// For messages.
pub const MAX_ATTACHED: usize = 5;
pub const MAX_UPLOAD: u64 = 10 << 20;
const MAX_FILE: u64 = 30 << 20;
/// Larger ones become JPEGs, because every request contains all images of the run.
const MAX_PNG: usize = 200_000;
const MAX_JPEG: usize = 450_000;
/// In one context. Keeps requests below the API's 32 MB.
pub const MAX_COUNT: usize = 50;

/// Images can need a lot of memory, so the hub opens one at a time.
static ONE: Semaphore = Semaphore::const_new(1);

#[derive(Deserialize)]
struct View {
    path: String,
    agent: Option<String>,
    region: Option<[u32; 4]>,
}

/// Returns the image, and a text about its size.
pub async fn view(hub: &Hub, me: &Agent, input: serde_json::Value) -> Result<(BetaImageBlockParam, String)> {
    let i: View = tools::parse(input)?;
    let target = tools::descendant(hub, me, i.agent.as_deref())?;
    let _permit = ONE.acquire().await?;
    let bytes = docker::read_file(hub, &target, &i.path, MAX_FILE).await?;
    let (image, text) = block(bytes, i.region).await?;
    Ok((image, format!("{}: {text}", i.path)))
}

async fn block(bytes: Vec<u8>, region: Option<[u32; 4]>) -> Result<(BetaImageBlockParam, String)> {
    let (data, format, text) = tokio::task::spawn_blocking(move || shrink(&bytes, region)).await??;
    let format = match format {
        ImageFormat::Png => BetaBase64ImageSourceMediaType::Png,
        _ => BetaBase64ImageSourceMediaType::Jpeg,
    };
    Ok((BetaImageBlockParam::from_bytes(data, format), text))
}

/// Prepares images for a message: one copy for the web UI, and one in ~/received of the agent that
/// gets the message. Returns their names.
pub async fn store(hub: &Hub, to: Option<i64>, files: Vec<Vec<u8>>) -> Result<Vec<String>> {
    ensure!(files.len() <= MAX_ATTACHED, "a message can have up to {MAX_ATTACHED} images");
    let dir = hub.cfg.data_dir.join("uploads");
    std::fs::create_dir_all(&dir)?;
    let mut names = vec![];
    for bytes in files {
        ensure!(bytes.len() as u64 <= MAX_UPLOAD, "an image is larger than {} MB", MAX_UPLOAD >> 20);
        let kind = match image::guess_format(&bytes) {
            Ok(ImageFormat::Png) => "png",
            Ok(ImageFormat::Jpeg) => "jpg",
            Ok(ImageFormat::Gif) => "gif",
            Ok(ImageFormat::WebP) => "webp",
            _ => bail!("only PNG, JPEG, GIF and WebP images can be sent"),
        };
        let name = format!("{}-{:08x}.{kind}", now(), rand::random::<u32>());
        let permit = ONE.acquire().await?;
        let copy = bytes.clone();
        tokio::task::spawn_blocking(move || shrink(&copy, None)).await??; // can it be shown?
        drop(permit);
        if let Some(id) = to {
            docker::ensure(hub, &hub.db.agent(id)?).await?;
            let script = "mkdir -p ~/received && base64 -d >~/received/$0";
            docker::exec(hub, id, &["bash", "-c", script, &name], &BASE64_STANDARD.encode(&bytes)).await?;
        }
        tokio::fs::write(dir.join(&name), bytes).await?;
        names.push(name);
    }
    Ok(names)
}

/// The copy for the web UI, with its content type.
pub async fn stored(hub: &Hub, name: &str) -> Result<(&'static str, Vec<u8>)> {
    let (stem, kind) = name.split_once('.').context("no such image")?;
    ensure!(stem.chars().all(|c| c.is_ascii_hexdigit() || c == '-'), "no such image");
    let kind = match kind {
        "png" => "image/png",
        "jpg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        _ => bail!("no such image"),
    };
    Ok((kind, tokio::fs::read(hub.cfg.data_dir.join("uploads").join(name)).await.context("no such image")?))
}

/// The images of messages that the agent sees for the first time. Later, it only sees where the files are.
/// `count` is the number of images in this run so far.
pub async fn of_new(hub: &Hub, messages: &[Message], count: &mut usize) -> Result<Vec<BetaContentBlockParam>> {
    let mut blocks = vec![];
    for m in messages.iter().filter(|m| m.new) {
        for name in &m.images {
            if *count >= MAX_COUNT {
                return Ok(blocks);
            }
            let _permit = ONE.acquire().await?;
            if let Ok((_, bytes)) = stored(hub, name).await {
                let (image, text) = block(bytes, None).await?;
                blocks.push(BetaContentBlockParam::text(format!("~/received/{name} of message #{}: {text}", m.id)));
                blocks.push(image.into());
                *count += 1;
            }
        }
    }
    Ok(blocks)
}

/// The content of a tool result.
pub fn content(image: BetaImageBlockParam, text: String) -> Vec<BetaToolResultBlockParamContentItem> {
    vec![image.into(), BetaTextBlockParam::new(text).into()]
}

/// A red square, to find out whether a model sees images.
pub fn red() -> Result<BetaImageBlockParam> {
    let mut png = vec![];
    DynamicImage::from(RgbaImage::from_pixel(112, 112, Rgba([230, 0, 0, 255]))).write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
    Ok(BetaImageBlockParam::from_bytes(png, BetaBase64ImageSourceMediaType::Png))
}

fn shrink(bytes: &[u8], region: Option<[u32; 4]>) -> Result<(Vec<u8>, ImageFormat, String)> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    let mut limits = Limits::default();
    limits.max_alloc = Some(400 << 20);
    limits.max_image_width = Some(30_000);
    limits.max_image_height = Some(30_000);
    reader.limits(limits);
    let mut decoder = reader.into_decoder().context("not an image that can be shown. PNG, JPEG, GIF and WebP work")?;
    let orientation = decoder.orientation()?;
    let mut img = DynamicImage::from_decoder(decoder)?;
    img.apply_orientation(orientation);
    let (width, height) = (img.width(), img.height());
    let mut text = format!("{width}x{height} pixels.");
    if let Some([x, y, w, h]) = region {
        ensure!(x < width && y < height && w > 0 && h > 0, "the region is outside the image, which has {width}x{height} pixels");
        img = img.crop_imm(x, y, w.min(width - x), h.min(height - y));
        text += &format!(" You see {}x{} pixels from {x},{y} on.", img.width(), img.height());
    }
    let (w, h) = size(img.width(), img.height());
    if (w, h) != (img.width(), img.height()) {
        text += &format!(" Shrunk to {w}x{h}. To see details, look at a smaller region.");
        img = img.resize_exact(w, h, FilterType::CatmullRom);
    }
    let mut png = vec![];
    img.write_to(&mut Cursor::new(&mut png), ImageFormat::Png)?;
    if png.len() <= MAX_PNG {
        return Ok((png, ImageFormat::Png, text));
    }
    // JPEG knows no transparency.
    let mut white = RgbaImage::from_pixel(w, h, Rgba([255; 4]));
    imageops::overlay(&mut white, &img.to_rgba8(), 0, 0);
    let img = DynamicImage::from(white).to_rgb8();
    let mut jpeg = vec![];
    for quality in [80, 60, 40, 20, 10] {
        jpeg.clear();
        JpegEncoder::new_with_quality(&mut jpeg, quality).encode_image(&img)?;
        if jpeg.len() <= MAX_JPEG {
            break;
        }
    }
    Ok((jpeg, ImageFormat::Jpeg, text))
}

/// The largest size with the same proportions that is within the limits.
fn size(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = (width as f64, height as f64);
    let mut scale = (MAX_EDGE / w.max(h)).min(1.0);
    while (w * scale / PATCH).ceil() * (h * scale / PATCH).ceil() > MAX_TOKENS {
        scale *= 0.995;
    }
    ((w * scale).floor().max(1.0) as u32, (h * scale).floor().max(1.0) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(img: impl Into<DynamicImage>) -> Vec<u8> {
        let mut out = vec![];
        img.into().write_to(&mut Cursor::new(&mut out), ImageFormat::Png).unwrap();
        out
    }

    #[test]
    fn images_are_shrunk() {
        assert_eq!(size(800, 600), (800, 600));
        assert_eq!(size(1, 1), (1, 1));
        for (w, h) in [(1920, 1080), (1280, 20_000), (30_000, 3), (5000, 5000)] {
            let (a, b) = size(w, h);
            let tokens = (a as f64 / PATCH).ceil() * (b as f64 / PATCH).ceil();
            assert!(a.max(b) <= 1568 && tokens <= MAX_TOKENS && (tokens > 1450.0 || a.max(b) > 1550), "{a}x{b}");
        }
        let page = png(RgbaImage::from_fn(1000, 9000, |_, y| if y < 8000 { Rgba([0, 0, 0, 255]) } else { Rgba([255, 0, 0, 255]) }));
        let (_, _, text) = shrink(&page, None).unwrap();
        assert!(text.starts_with("1000x9000 pixels. Shrunk to"), "{text}");
        let (part, _, text) = shrink(&page, Some([100, 8500, 400, 9999])).unwrap();
        let part = image::load_from_memory(&part).unwrap().to_rgb8();
        assert_eq!((part.dimensions(), part.get_pixel(0, 0).0), ((400, 500), [255, 0, 0]));
        assert!(text.contains("You see 400x500 pixels from 100,8500 on.") && !text.contains("Shrunk"), "{text}");
        assert!(shrink(&page, Some([1000, 0, 5, 5])).is_err());
        assert!(shrink(b"hello", None).is_err());
    }

    #[test]
    fn large_images_become_small_files() {
        let mut x = 1u32;
        let noise = png(RgbaImage::from_fn(1900, 1000, |_, _| {
            x = x.wrapping_mul(1664525).wrapping_add(1013904223);
            Rgba([(x >> 24) as u8, (x >> 16) as u8, (x >> 8) as u8, 255])
        }));
        let (data, format, _) = shrink(&noise, None).unwrap();
        assert!(format == ImageFormat::Jpeg && data.len() <= MAX_JPEG && MAX_JPEG * 4 / 3 * MAX_COUNT <= 30_000_000, "{}", data.len());
        let clear = png(RgbaImage::from_pixel(10, 10, Rgba([0, 0, 0, 0])));
        assert_eq!(shrink(&clear, None).unwrap().1, ImageFormat::Png);
    }
}
