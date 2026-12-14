//! Google AI Studio (the Gemini Interactions API) for the Nano Banana image models.
//!
//! Generation and editing with up to 14 reference images, Google Search grounding, video input,
//! hard-mask inpainting, continued edits, upscaling to 8K, layer separation, layered SVG,
//! object cutouts, metric depth maps, surface normals, instance segmentation and flipbook
//! animation sheets. The API key travels only in the `x-goog-api-key` header to Google's HTTPS
//! endpoint, and every picture arrives inline as base64: nothing is downloaded from elsewhere.

use super::{Backend, MAX_JSON, TIMEOUT, check_cancel, decode_bounded, progress, provider_error, read_response, sleep_cancellable};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::imageops::FilterType;
use photocraft_codecs::{ChannelLayout, EncodeOptions, Format, Image};
use photocraft_ui_egui::{DirectEvent, DirectImage, DirectRequest};
use reqwest::blocking::RequestBuilder;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Sender};
use std::time::{Duration, Instant};

/// The Gemini API (v1beta), which serves the Interactions endpoint.
pub(super) const BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
/// The API revision Google's image-generation REST examples are written against.
const API_REVISION: &str = "2026-05-20";
const PROVIDER: &str = "Google AI Studio";
const NB3: &str = "gemini-nano-banana-3";
/// A finished interaction carries its pictures inline: several 4K PNGs, or one 8K PNG, as base64.
const MAX_RESPONSE: usize = 640 << 20;
/// One returned picture at most (an 8K PNG), and all of a request's pictures together.
const MAX_PICTURE: usize = 256 << 20;
const MAX_PICTURES: usize = 512 << 20;
/// Inline input pictures together, as raw bytes, so a request body stays under about 20 MB.
const INPUT_BUDGET: usize = 13 << 20;
/// 4K, 8K, layer separation and high thinking take minutes (Google suggests at least 300 s).
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20 * 60);
/// Most objects one cutout run extracts (one request, and one billed picture, each).
pub(super) const MAX_OBJECTS: usize = 10;
/// Layer separation: layers asked for, background included.
pub(super) const LAYER_COUNTS: std::ops::RangeInclusive<u32> = 2..=8;
/// Hard-mask edits: the base picture's shorter side at least, and its pixels at most (the 2K
/// patch budget).
const MASK_MIN_SIDE: u32 = 512;
const MASK_MAX_PIXELS: u64 = 2048 * 2048;
/// 8K upscaling refuses a 1K-tier input: it needs more than this many 32-pixel patches.
const UPSCALE_8K_MIN_PATCHES: u64 = 2048;
/// Upscaling input: sides of 16 to 16,384 pixels, at most 8192 x 8192 pixels in all.
const UPSCALE_MAX_PIXELS: u64 = 8192 * 8192;

const RATIOS: &[&str] = &["1:1", "1:4", "1:8", "2:3", "3:2", "3:4", "4:1", "4:3", "4:5", "5:4", "8:1", "9:16", "16:9", "21:9"];
/// Nano Banana Pro draws neither the 1:4 and 1:8 strips nor their wide twins.
const PRO_RATIOS: &[&str] = &["1:1", "2:3", "3:2", "3:4", "4:3", "4:5", "5:4", "9:16", "16:9", "21:9"];

/// The documented depth legend: colours of the rainbow ramp and their distances in metres.
const DEPTH_LEGEND: &[([u8; 3], f64)] = &[
    ([0, 0, 0], 0.0),
    ([128, 0, 0], 0.38),
    ([255, 0, 0], 0.80),
    ([255, 128, 0], 1.28),
    ([255, 255, 0], 1.83),
    ([128, 255, 0], 2.47),
    ([0, 255, 0], 3.23),
    ([0, 255, 128], 4.14),
    ([0, 255, 255], 5.28),
    ([0, 128, 255], 6.73),
    ([0, 0, 255], 8.71),
    ([128, 0, 255], 11.6),
    ([255, 0, 255], 16.5),
    ([255, 128, 192], 27.4),
    ([255, 200, 230], 50.0),
    ([255, 255, 255], f64::INFINITY),
];

const DEPTH_PROMPT: &str = "Produce a metric depth map of this image using a continuous rainbow gradient, aligned 1:1 with every pixel. Color each pixel by its distance from the camera: black (0,0,0) at 0 m, dark red (128,0,0) at 0.38 m, red (255,0,0) at 0.80 m, orange (255,128,0) at 1.28 m, yellow (255,255,0) at 1.83 m, yellow-green (128,255,0) at 2.47 m, green (0,255,0) at 3.23 m, aquamarine (0,255,128) at 4.14 m, cyan (0,255,255) at 5.28 m, sky blue (0,128,255) at 6.73 m, blue (0,0,255) at 8.71 m, violet (128,0,255) at 11.6 m, magenta (255,0,255) at 16.5 m, pink (255,128,192) at 27.4 m, pale pink (255,200,230) at 50 m and white (255,255,255) at infinity, such as the sky. Blend smoothly between these colors. Keep none of the original colors, textures, lighting or shadows. Treat glass and windows as see-through and show the depth of what lies behind them.";

const NORMALS_PROMPT: &str = "Generate a camera-space 3D surface normal map aligned 1:1 with every pixel of this image. In camera space +x points right, +y points up and +z points toward the viewer. Encode each normal as R = (1 - nx) / 2 * 255, G = (1 + ny) / 2 * 255, B = (1 + nz) / 2 * 255, so a surface facing the camera is (128,128,255), one facing left (255,128,128), facing right (0,128,128), facing up (128,255,128) and facing down (128,0,128). Remove all lighting, shadows, reflections, textures and colors: show only the orientation of every surface, smooth across curved surfaces and even across flat ones.";

/// The Google model a YorusAi model id runs, or `None` for the other providers' models.
pub(super) fn model(id: &str) -> Option<&'static str> {
    match id {
        "nano-banana-3" => Some(NB3),
        "google-nano-banana-2.1" => Some("gemini-nano-banana-2.1"),
        "google-nano-banana-2" => Some("gemini-3.1-flash-image"),
        "google-nano-banana-pro" => Some("gemini-3-pro-image"),
        _ => None,
    }
}

fn label(model: &str) -> &'static str {
    match model {
        "gemini-nano-banana-2.1" => "Nano Banana 2.1",
        "gemini-3.1-flash-image" => "Nano Banana 2",
        "gemini-3-pro-image" => "Nano Banana Pro",
        _ => "Nano Banana 3",
    }
}

/// Whether a request runs at Google: a Google model, or an Extract (Nano Banana 3's own tools).
pub(super) fn routes_here(request: &DirectRequest) -> bool {
    request.operation == "extract" || model(&request.model).is_some()
}

fn ratios(model: &str) -> &'static [&'static str] {
    if model == "gemini-3-pro-image" { PRO_RATIOS } else { RATIOS }
}

fn sizes(model: &str) -> &'static [&'static str] {
    if model == NB3 { &["1K", "2K", "4K", "8K"] } else { &["1K", "2K", "4K"] }
}

fn ratio_value(ratio: &str) -> Option<f64> {
    let (width, height) = ratio.split_once(':')?;
    let (width, height) = (width.parse::<f64>().ok()?, height.parse::<f64>().ok()?);
    (width > 0.0 && height > 0.0).then_some(width / height)
}

/// The supported ratio nearest the shape of `size` (closest on a log scale, so 2:1 is as far
/// from 1:1 as 1:2 is).
fn nearest_ratio(model: &str, size: [u32; 2]) -> &'static str {
    let shape = (f64::from(size[0].max(1)) / f64::from(size[1].max(1))).ln();
    let distance = |ratio: &str| ratio_value(ratio).map_or(f64::INFINITY, |value| (value.ln() - shape).abs());
    ratios(model).iter().copied().min_by(|a, b| distance(a).total_cmp(&distance(b))).unwrap_or("1:1")
}

/// The aspect ratio to ask for: an explicit supported one, otherwise the one nearest `size`.
fn requested_ratio(model: &str, ratio: &str, size: [u32; 2]) -> &'static str {
    ratios(model).iter().copied().find(|supported| *supported == ratio).unwrap_or_else(|| nearest_ratio(model, size))
}

fn tier(model: &str, resolution: &str) -> &'static str {
    sizes(model).iter().copied().find(|size| *size == resolution).unwrap_or("1K")
}

/// `generation_config` for `model` at a thinking `level`. Nano Banana 3 takes minimal, medium
/// (its default) or high; the Nano Banana 2 models only minimal or high, so their default is left
/// to the model; Nano Banana Pro always thinks and takes no level.
fn thinking(model: &str, level: &str) -> Option<Value> {
    match (model, level) {
        (NB3, "minimal" | "high") => Some(json!({"thinking_level": level})),
        (NB3, _) => Some(json!({"thinking_level": "medium"})),
        ("gemini-nano-banana-2.1" | "gemini-3.1-flash-image", "minimal" | "high") => Some(json!({"thinking_level": level})),
        _ => None,
    }
}

/// Google Search grounding: `web`, or `web_image` (web and image search, where the model has it).
fn search_tools(model: &str, search: &str) -> Option<Value> {
    match search {
        "web_image" if model != "gemini-3-pro-image" => Some(json!([{"type": "google_search", "search_types": ["web_search", "image_search"]}])),
        "web" | "web_image" => Some(json!([{"type": "google_search"}])),
        _ => None,
    }
}

/// Interaction ids are opaque; these bounds keep one safe inside a request path.
fn valid_interaction(id: &str) -> bool {
    !id.is_empty() && id.len() <= 256 && id.bytes().all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'))
}

/// A public YouTube address, the only video Google reads by link.
fn valid_video(url: &str) -> bool {
    let Ok(parsed) = reqwest::Url::parse(url) else { return false };
    parsed.scheme() == "https"
        && parsed.username().is_empty()
        && parsed.password().is_none()
        && matches!(parsed.host_str(), Some("www.youtube.com" | "youtube.com" | "m.youtube.com" | "youtu.be"))
        && url.len() <= 512
}

/// Names a user listed, one per line or separated by commas.
pub(super) fn names(text: &str) -> Vec<String> {
    text.split(['\n', ',', ';'])
        .map(|name| name.trim().chars().filter(|c| !c.is_control()).take(120).collect::<String>())
        .filter(|name| !name.is_empty())
        .collect()
}

/// Google-only checks of a request, before anything is sent.
pub(super) fn validate(request: &DirectRequest) -> Result<(), String> {
    let options = &request.google;
    let google_model = model(&request.model);
    let nb3 = google_model == Some(NB3);
    if !["", "minimal", "medium", "high"].contains(&options.thinking.as_str()) {
        return Err("Thinking must be minimal, medium or high.".into());
    }
    if !["", "off", "web", "web_image"].contains(&options.search.as_str()) {
        return Err("Search grounding must be off, web or web_image.".into());
    }
    if !["", "auto", "opaque", "transparent"].contains(&request.background.as_str()) && google_model.is_some() {
        return Err("Background must be auto, opaque or transparent.".into());
    }
    if request.background == "transparent" && google_model.is_some() && !nb3 {
        return Err("Transparent backgrounds need Nano Banana 3.".into());
    }
    if !options.video_url.is_empty() && !valid_video(&options.video_url) {
        return Err("Video input must be a public YouTube address (https://www.youtube.com/watch?v=… or https://youtu.be/…).".into());
    }
    if !options.previous_interaction.is_empty() && !valid_interaction(&options.previous_interaction) {
        return Err("The previous Google interaction is no longer valid; turn off Continue and try again.".into());
    }
    if !options.previous_interaction.is_empty() && !options.keep_history {
        return Err("Continuing an edit needs Google to keep the previous request (turn on Keep for follow-up edits).".into());
    }
    if ![0, 4, 9, 16].contains(&options.animation_frames) {
        return Err("Animations use 4, 9 or 16 frames.".into());
    }
    if (options.svg || options.hard_mask) && !nb3 {
        return Err("Layered SVG and hard-mask edits need Nano Banana 3.".into());
    }
    if options.hard_mask && request.operation == "remix" && request.mask.is_none() {
        return Err("A hard-mask edit needs a selection.".into());
    }
    if options.svg && !options.previous_interaction.is_empty() {
        return Err("Layered SVG starts a new request; turn off Continue.".into());
    }
    match request.operation.as_str() {
        "upscale" if !nb3 => return Err("Google upscaling runs on Nano Banana 3.".into()),
        "upscale" if !["2K", "4K", "8K"].contains(&options.upscale_size.as_str()) => return Err("Nano Banana 3 upscales to 2K, 4K or 8K.".into()),
        "layers" if !nb3 => return Err("Google layer separation runs on Nano Banana 3.".into()),
        "layers" if !LAYER_COUNTS.contains(&options.layer_count) => return Err("Ask for 2 to 8 layers.".into()),
        "extract" if !["objects", "depth", "normals", "segmentation"].contains(&options.extract.as_str()) => {
            return Err("Extract objects, depth, normals or segmentation.".into());
        }
        "extract" if names(&options.objects).len() > MAX_OBJECTS => return Err(format!("Extract at most {MAX_OBJECTS} objects at a time.")),
        _ => {}
    }
    Ok(())
}

type Rgba = image::RgbaImage;
/// Where the original picture lies in a padded one, as fractions of the padded size.
type Window = [f64; 4];
const WHOLE: Window = [0.0, 0.0, 1.0, 1.0];

fn picture(bytes: &[u8]) -> Result<Rgba, String> {
    let source = decode_bounded(bytes)?;
    Rgba::from_raw(source.width(), source.height(), source.to_rgba8()).ok_or_else(|| "The image could not be prepared for Google AI Studio.".to_owned())
}

/// `rgba` encoded for an inline input: PNG when `png` or when any pixel is see-through, JPEG
/// (quality 92) otherwise.
fn encode(rgba: &Rgba, png: bool) -> Result<(&'static str, Vec<u8>), String> {
    let (width, height) = rgba.dimensions();
    let options = EncodeOptions { jpeg_quality: 92, embed_metadata: false, ..Default::default() };
    if png || rgba.pixels().any(|pixel| pixel.0[3] != u8::MAX) {
        let image = Image::from_u8(width, height, ChannelLayout::Rgba, rgba.as_raw().clone()).map_err(|_| "The image could not be prepared.".to_owned())?;
        let bytes = photocraft_codecs::encode(&image, Format::Png, &options).map_err(|_| "The image could not be encoded.".to_owned())?;
        return Ok(("image/png", bytes));
    }
    let rgb: Vec<u8> = rgba.pixels().flat_map(|pixel| [pixel.0[0], pixel.0[1], pixel.0[2]]).collect();
    let image = Image::from_u8(width, height, ChannelLayout::Rgb, rgb).map_err(|_| "The image could not be prepared.".to_owned())?;
    let bytes = photocraft_codecs::encode(&image, Format::Jpeg, &options).map_err(|_| "The image could not be encoded.".to_owned())?;
    Ok(("image/jpeg", bytes))
}

/// `rgba` within `max_side` pixels, then reduced until its encoding fits `budget` bytes.
fn fit(rgba: &Rgba, max_side: u32, budget: usize, png: bool) -> Result<(&'static str, Vec<u8>), String> {
    let (width, height) = rgba.dimensions();
    let longest = width.max(height).max(1);
    let mut side = max_side.min(longest).max(1);
    loop {
        let scale = f64::from(side) / f64::from(longest);
        let size = (((f64::from(width) * scale).round() as u32).max(1), ((f64::from(height) * scale).round() as u32).max(1));
        let encoded =
            if size == (width, height) { encode(rgba, png)? } else { encode(&image::imageops::resize(rgba, size.0, size.1, FilterType::CatmullRom), png)? };
        if encoded.1.len() <= budget {
            return Ok(encoded);
        }
        if side <= 64 {
            return Err("An input image is too large to send to Google AI Studio.".into());
        }
        side = side * 3 / 4;
    }
}

/// The base picture and the black-and-white mask of a hard-mask edit, as PNGs of one size: the
/// base's shorter side at least 512 pixels, within the 2K patch budget, reduced further (never
/// below 512) until both fit the request. White (over 127) may change, black is kept.
fn mask_pair(base: &Rgba, mask: &Rgba) -> Result<(Vec<u8>, Vec<u8>), String> {
    let (mut width, mut height) = mask_size(base.width(), base.height());
    loop {
        let sized = image::imageops::resize(base, width, height, FilterType::CatmullRom);
        let marks = image::imageops::resize(mask, width, height, FilterType::Nearest);
        let marks = Rgba::from_fn(width, height, |x, y| {
            let [r, g, b, _] = marks.get_pixel(x, y).0;
            let white = (u16::from(r) + u16::from(g) + u16::from(b)) / 3 > 127;
            if white { image::Rgba([255, 255, 255, 255]) } else { image::Rgba([0, 0, 0, 255]) }
        });
        if !marks.pixels().any(|pixel| pixel.0[0] == 255) {
            return Err("The selection is too small to edit with a hard mask; select a larger area.".into());
        }
        let (base_png, mask_png) = (png(&sized)?, png(&marks)?);
        if base_png.len() + mask_png.len() <= INPUT_BUDGET {
            return Ok((base_png, mask_png));
        }
        let shorter = width.min(height);
        if shorter <= MASK_MIN_SIDE {
            return Err("The selected area is too detailed to send losslessly for a hard-mask edit; select a smaller area or turn off the hard mask.".into());
        }
        let scale = (f64::from(shorter) * 0.85).max(f64::from(MASK_MIN_SIDE)) / f64::from(shorter);
        (width, height) = (((f64::from(width) * scale).round() as u32).max(1), ((f64::from(height) * scale).round() as u32).max(1));
    }
}

/// `rgba` widened or heightened to the `ratio` shape around its centre, so a model that draws
/// only fixed ratios returns the picture unstretched. The new margin repeats the edge pixels,
/// or is `fill` (a mask's "keep" black). Returns where the original lies, to crop results back.
fn pad_to_ratio(rgba: &Rgba, ratio: f64, fill: Option<image::Rgba<u8>>) -> (Rgba, Window) {
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 || !ratio.is_finite() || ratio <= 0.0 {
        return (rgba.clone(), WHOLE);
    }
    let shape = f64::from(width) / f64::from(height);
    let (padded_width, padded_height) = if shape < ratio {
        (((f64::from(height) * ratio).round() as u32).max(width), height)
    } else {
        (width, ((f64::from(width) / ratio).round() as u32).max(height))
    };
    if (padded_width, padded_height) == (width, height) {
        return (rgba.clone(), WHOLE);
    }
    let (left, top) = ((padded_width - width) / 2, (padded_height - height) / 2);
    let padded = Rgba::from_fn(padded_width, padded_height, |x, y| {
        let inside = (left..left + width).contains(&x) && (top..top + height).contains(&y);
        match fill {
            Some(color) if !inside => color,
            _ => *rgba.get_pixel(x.saturating_sub(left).min(width - 1), y.saturating_sub(top).min(height - 1)),
        }
    });
    let window = [
        f64::from(left) / f64::from(padded_width),
        f64::from(top) / f64::from(padded_height),
        f64::from(left + width) / f64::from(padded_width),
        f64::from(top + height) / f64::from(padded_height),
    ];
    (padded, window)
}

fn png(rgba: &Rgba) -> Result<Vec<u8>, String> {
    encode(rgba, true).map(|(_, bytes)| bytes)
}

/// A returned picture cropped to `window` (fractions of its size), as PNG; the whole picture as
/// it came when nothing was padded.
fn crop(bytes: &[u8], window: Window) -> Result<Vec<u8>, String> {
    if window == WHOLE {
        return Ok(bytes.to_vec());
    }
    let rgba = picture(bytes)?;
    let (width, height) = rgba.dimensions();
    let edge = |fraction: f64, size: u32| (fraction * f64::from(size)).round().clamp(0.0, f64::from(size)) as u32;
    let (x0, y0, x1, y1) = (edge(window[0], width), edge(window[1], height), edge(window[2], width), edge(window[3], height));
    if x1 <= x0 || y1 <= y0 {
        return Err("Google AI Studio returned a picture too small to crop to the selection.".into());
    }
    png(&image::imageops::crop_imm(&rgba, x0, y0, x1 - x0, y1 - y0).to_image())
}

fn image_item(mime: &str, bytes: &[u8]) -> Value {
    json!({"type": "image", "mime_type": mime, "data": BASE64.encode(bytes)})
}

/// A PNG marked as the base image or the mask of a hard-mask edit.
fn marked_item(bytes: &[u8], reference: &str) -> Value {
    json!({"type": "image", "mime_type": "image/png", "data": BASE64.encode(bytes), "annotations": [{"type": "image_metadata", "reference_type": reference}]})
}

fn text_item(text: &str) -> Value {
    json!({"type": "text", "text": text})
}

/// What a finished interaction produced: its id, pictures (MIME type and bytes) and text.
#[derive(Debug, Default)]
struct Produced {
    id: String,
    pictures: Vec<(String, Vec<u8>)>,
    text: String,
}

fn produced(data: &Value) -> Result<Produced, String> {
    let status = data.get("status").and_then(Value::as_str).unwrap_or("completed");
    let errors: Vec<String> = data
        .get("errors")
        .and_then(Value::as_array)
        .map(|errors| errors.iter().filter_map(|error| error.get("message").and_then(Value::as_str)).map(str::to_owned).collect())
        .unwrap_or_default();
    if status != "completed" {
        if status == "cancelled" {
            return Err("Cancelled.".into());
        }
        let detail = if errors.is_empty() { String::new() } else { format!(": {}", errors.join(" ")) };
        return Err(sanitized(&format!("{PROVIDER}: the request ended as {status}{detail}")));
    }
    let mut out =
        Produced { id: data.get("id").and_then(Value::as_str).filter(|id| valid_interaction(id)).unwrap_or_default().to_owned(), ..Default::default() };
    let mut items: Vec<&Value> = Vec::new();
    for step in data.get("steps").and_then(Value::as_array).into_iter().flatten() {
        if step.get("type").and_then(Value::as_str) == Some("model_output") {
            items.extend(step.get("content").and_then(Value::as_array).into_iter().flatten());
        }
    }
    // Earlier revisions listed the output directly.
    items.extend(data.get("outputs").and_then(Value::as_array).into_iter().flatten());
    let (mut texts, mut sources, mut total) = (Vec::new(), Vec::new(), 0usize);
    for item in items {
        match item.get("type").and_then(Value::as_str) {
            Some("image") => {
                let mime = item.get("mime_type").or_else(|| item.get("mimeType")).and_then(Value::as_str).unwrap_or("image/png");
                let encoded = item.get("data").and_then(Value::as_str).ok_or("Google AI Studio returned a picture without data.")?;
                if encoded.len() > MAX_PICTURE.div_ceil(3) * 4 {
                    return Err("A returned picture exceeds 256 MiB.".into());
                }
                let bytes = BASE64.decode(encoded).map_err(|_| "Google AI Studio returned invalid picture data.".to_owned())?;
                total = total.saturating_add(bytes.len());
                if total > MAX_PICTURES {
                    return Err("The returned pictures exceed 512 MiB together.".into());
                }
                out.pictures.push((mime.chars().take(64).collect(), bytes));
            }
            Some("text") => {
                if let Some(text) = item.get("text").and_then(Value::as_str).map(str::trim).filter(|text| !text.is_empty()) {
                    texts.push(text.to_owned());
                }
                for annotation in item.get("annotations").and_then(Value::as_array).into_iter().flatten() {
                    if let Some(url) = annotation.get("url").and_then(Value::as_str).filter(|url| url.starts_with("https://")) {
                        let title = annotation.get("title").and_then(Value::as_str).unwrap_or(url);
                        let line = format!("{title} — {url}");
                        if !sources.contains(&line) {
                            sources.push(line);
                        }
                    }
                }
            }
            _ => {}
        }
    }
    let mut text = texts.join("\n\n");
    if !sources.is_empty() {
        text.push_str(&format!("\n\nSources:\n{}", sources.join("\n")));
    }
    out.text = sanitized(text.trim());
    Ok(out)
}

/// Model text for the panel: no control characters, at most 4,000 characters.
fn sanitized(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() || *c == '\n').take(4000).collect()
}

/// A returned raster picture, checked as the engine will decode it.
fn raster(mime: &str, bytes: Vec<u8>) -> Result<Vec<u8>, String> {
    if mime.contains("svg") {
        return Err("Google AI Studio returned an SVG where a picture was expected.".into());
    }
    decode_bounded(&bytes)?;
    Ok(bytes)
}

fn result(bytes: Vec<u8>, name: impl Into<String>, z_index: i32, separate: bool) -> DirectImage {
    DirectImage { bytes, name: name.into(), z_index, bounds: None, separate }
}

/// Distance in metres of a colour of the depth legend's ramp: that of the nearest point on it
/// (infinite for white, the sky).
fn depth_of(rgb: [u8; 3]) -> f64 {
    let point = rgb.map(f64::from);
    let mut best = (f64::INFINITY, 0.0);
    for (&(a, near), &(b, far)) in DEPTH_LEGEND.iter().zip(DEPTH_LEGEND.iter().skip(1)) {
        let (a, b) = (a.map(f64::from), b.map(f64::from));
        let along = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let length = along.iter().map(|v| v * v).sum::<f64>();
        let t = if length > 0.0 { ((0..3).map(|i| (point[i] - a[i]) * along[i]).sum::<f64>() / length).clamp(0.0, 1.0) } else { 0.0 };
        let distance = (0..3).map(|i| (point[i] - (a[i] + t * along[i])).powi(2)).sum::<f64>();
        if distance < best.0 {
            // The last step runs to infinity: interpolate its inverse distance instead.
            let metres = if far.is_infinite() { if t >= 1.0 { f64::INFINITY } else { near / (1.0 - t) } } else { near + t * (far - near) };
            best = (distance, metres);
        }
    }
    best.1
}

/// A metric rainbow depth map as 16-bit grayscale, near light and far dark (on a log scale up to
/// 50 m; the sky is black), for depth of field, fog and relighting.
fn gray_depth(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let rgba = picture(bytes)?;
    // Each colour is looked up once on a 64-level-per-channel table.
    let mut table = vec![0u16; 64 * 64 * 64];
    for (index, value) in table.iter_mut().enumerate() {
        let level = |shift: usize| ((((index >> shift) & 63) as u32 * 255 + 31) / 63) as u8;
        let metres = depth_of([level(12), level(6), level(0)]);
        let gray = if metres.is_finite() { (1.0 - (1.0 + metres).ln() / 51f64.ln()).clamp(0.0, 1.0) } else { 0.0 };
        *value = (gray * 65535.0).round() as u16;
    }
    let values: Vec<u16> = rgba
        .pixels()
        .map(|pixel| {
            let [r, g, b, _] = pixel.0;
            table.get(((usize::from(r) >> 2) << 12) | ((usize::from(g) >> 2) << 6) | (usize::from(b) >> 2)).copied().unwrap_or(0)
        })
        .collect();
    let image =
        Image::from_u16(rgba.width(), rgba.height(), ChannelLayout::Gray, &values).map_err(|_| "Could not build the grayscale depth map.".to_owned())?;
    photocraft_codecs::encode(&image, Format::Png, &EncodeOptions { embed_metadata: false, ..Default::default() })
        .map_err(|_| "Could not encode the grayscale depth map.".into())
}

/// The base picture of a hard-mask edit: its shorter side at least 512 pixels, within the 2K
/// patch budget.
fn mask_size(width: u32, height: u32) -> (u32, u32) {
    let (w, h) = (f64::from(width.max(1)), f64::from(height.max(1)));
    let grow = f64::from(MASK_MIN_SIDE) / w.min(h);
    let shrink = (MASK_MAX_PIXELS as f64 / (w * h)).sqrt();
    let scale = if grow > 1.0 { grow.min(shrink) } else { shrink.min(1.0) };
    (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1))
}

/// Patches of 32 pixels a picture holds; Google sizes inputs by them.
fn patches(width: u32, height: u32) -> u64 {
    u64::from(width.div_ceil(32)) * u64::from(height.div_ceil(32))
}

fn sheet_prompt(columns: u32, count: u32, prompt: &str, animate_reference: bool) -> String {
    let start = if animate_reference { " Animate the provided image: the first frame matches it exactly." } else { "" };
    format!(
        "Create one {columns} x {columns} flipbook sprite sheet holding {count} consecutive frames of a smooth, looping animation of: {prompt}.{start} Lay the frames out in a perfectly even grid read left to right, then top to bottom, every cell exactly the same size, with no borders, gaps, gutters, frame numbers or labels. Keep the camera, framing, scale, lighting and style identical in every frame: only the motion changes, and the last frame leads back into the first."
    )
}

fn layer_prompt(count: u32, names: &[String], instructions: &str) -> String {
    let mut list = String::new();
    if names.is_empty() {
        list.push_str(&format!("Layers 1 to {} each hold one main foreground element or group, from the farthest to the nearest.", count - 1));
    } else {
        for (index, name) in names.iter().enumerate().take(count as usize - 1) {
            list.push_str(&format!(" Layer {}: {name}.", index + 1));
        }
    }
    let mut prompt = format!(
        "Split this image into exactly {count} separate full-canvas layers for compositing, returned as {count} images in order, layer 0 first. Every layer keeps the exact original canvas size, pixel coordinates and scale: never re-center, enlarge, crop or move anything. Layer 0 is the clean background: remove every foreground element and inpaint the space behind it. {} Every layer other than layer 0 shows only its element on a fully transparent background, with soft edges and fine details intact. Stacked in order from layer 0 up, the layers recreate the original image exactly.",
        list.trim()
    );
    if !instructions.trim().is_empty() {
        prompt.push_str(&format!("\n\nAdditional instructions: {}", instructions.trim()));
    }
    prompt
}

fn cutout_prompt(object: &str, centered: bool) -> String {
    if centered {
        format!(
            "Segment and extract only the {object} onto a transparent background. Center the isolated object on the canvas with even transparent margins and preserve all fine details."
        )
    } else {
        format!(
            "Segment and extract only the {object} onto a transparent background. Keep the object at its exact original canvas position and scale, with its original lighting and fine edge detail such as hair, fur, glass and thin parts. Remove every other object, the background and all shadows."
        )
    }
}

fn segmentation_prompt(things: &[String]) -> String {
    let thing = if things.is_empty() { "separate object".to_owned() } else { things.join(", ") };
    format!(
        "Segment each {thing} in a distinct solid color, the other pixels will be solid black. Fill every instance completely with one flat color, with no gradients, outlines, borders, labels or shading, and keep every instance at its exact position and size."
    )
}

impl Backend {
    /// Run a Direct request at Google AI Studio.
    pub(super) fn google_generate(&self, request: &DirectRequest, key: &str, events: &Sender<DirectEvent>) -> Result<Vec<DirectImage>, String> {
        let chosen = model(&request.model).unwrap_or(NB3);
        match request.operation.as_str() {
            "upscale" => self.google_upscale(request, key, events),
            "layers" => self.google_layers(request, key, events),
            "extract" => self.google_extract(request, key, events),
            _ if request.google.svg => self.google_svg(request, key, events),
            _ => self.google_remix(request, chosen, key, events),
        }
    }

    /// POST a new interaction and wait for it, without blocking cancellation: the request runs
    /// on its own thread, and a cancelled one is left to finish unseen.
    fn interaction(&self, body: &Value, key: &str, cancel: &AtomicBool, events: &Sender<DirectEvent>, doing: &str) -> Result<Value, String> {
        check_cancel(cancel)?;
        let builder = self
            .client
            .post(format!("{}/interactions", self.google))
            .header("x-goog-api-key", key)
            .header("Api-Revision", API_REVISION)
            .timeout(REQUEST_TIMEOUT)
            .json(body);
        let (sender, receiver) = mpsc::channel();
        let secret = key.to_owned();
        std::thread::Builder::new()
            .name("yorusphoto-google".into())
            .spawn(move || {
                let _ = sender.send(google_json(builder, &secret));
            })
            .map_err(|_| "Could not start the Google AI Studio request.".to_owned())?;
        progress(events, &format!("{doing}…"));
        let started = Instant::now();
        let mut shown = Instant::now();
        let data = loop {
            match receiver.recv_timeout(Duration::from_millis(100)) {
                Ok(result) => break result?,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    check_cancel(cancel)?;
                    if shown.elapsed() >= Duration::from_secs(5) {
                        progress(events, &format!("{doing}… {} s", started.elapsed().as_secs()));
                        shown = Instant::now();
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err("The Google AI Studio request stopped unexpectedly.".into()),
            }
        };
        self.finished(data, key, cancel, events)
    }

    /// An interaction still running (one Google finishes in the background) is polled until done.
    fn finished(&self, mut data: Value, key: &str, cancel: &AtomicBool, events: &Sender<DirectEvent>) -> Result<Value, String> {
        let deadline = Instant::now() + TIMEOUT;
        while data.get("status").and_then(Value::as_str) == Some("in_progress") {
            let id = data.get("id").and_then(Value::as_str).unwrap_or_default().to_owned();
            if !valid_interaction(&id) {
                return Err("Google AI Studio returned an invalid interaction identifier.".into());
            }
            if cancel.load(Ordering::Relaxed) || Instant::now() >= deadline {
                self.cancel_interaction(&id, key);
                return Err(if cancel.load(Ordering::Relaxed) { "Cancelled." } else { "Google AI Studio: generation timed out." }.into());
            }
            progress(events, "Still generating at Google AI Studio…");
            if let Err(error) = sleep_cancellable(self.poll_interval, cancel) {
                self.cancel_interaction(&id, key);
                return Err(error);
            }
            let poll = self.client.get(format!("{}/interactions/{id}", self.google)).header("x-goog-api-key", key).header("Api-Revision", API_REVISION);
            data = match google_json(poll, key) {
                Ok(data) => data,
                Err(error) => {
                    self.cancel_interaction(&id, key);
                    return Err(error);
                }
            };
        }
        Ok(data)
    }

    fn cancel_interaction(&self, id: &str, key: &str) {
        if valid_interaction(id) {
            let _ = self
                .client
                .post(format!("{}/interactions/{id}/cancel", self.google))
                .header("x-goog-api-key", key)
                .header("Api-Revision", API_REVISION)
                .timeout(Duration::from_secs(5))
                .send();
        }
    }

    /// Send `body` and read what it produced, reporting the interaction for continued edits.
    fn run(&self, body: &Value, request: &DirectRequest, key: &str, events: &Sender<DirectEvent>, doing: &str) -> Result<Produced, String> {
        let data = self.interaction(body, key, &request.cancel, events, doing)?;
        let out = produced(&data)?;
        // Always reported: an interaction Google did not keep cannot be continued.
        let _ = events.send(DirectEvent::Interaction { id: if request.google.keep_history { out.id.clone() } else { String::new() }, text: out.text.clone() });
        if out.pictures.is_empty() {
            let why = if out.text.is_empty() { String::new() } else { format!(" It said: {}", out.text.chars().take(600).collect::<String>()) };
            return Err(format!("{PROVIDER} returned no picture.{why}"));
        }
        Ok(out)
    }

    /// A request body with the options every request shares.
    fn body(request: &DirectRequest, model: &str, input: Value, format: Value, config: Option<Value>) -> Value {
        let mut body = json!({"model": model, "input": input, "response_format": format});
        if let Some(config) = config {
            body["generation_config"] = config;
        }
        if !request.google.keep_history {
            body["store"] = json!(false);
        }
        body
    }

    fn google_remix(&self, request: &DirectRequest, model: &'static str, key: &str, events: &Sender<DirectEvent>) -> Result<Vec<DirectImage>, String> {
        let options = &request.google;
        let label = label(model);
        let frames = options.animation_frames;
        let columns = match frames {
            4 => 2,
            9 => 3,
            16 => 4,
            _ => 0,
        };
        let mask_edit = options.hard_mask && request.mask.is_some() && model == NB3 && columns == 0;
        // An aspect ratio the user chose is drawn as asked; Auto keeps the selection's shape.
        let explicit = ratios(model).contains(&request.ratio.as_str());
        progress(events, "Preparing images for Google AI Studio…");
        let mut images = Vec::new();
        let mut window = WHOLE;
        let mut used = 0usize;
        let mut shape = request.input_size;
        if let Some(base) = &request.reference {
            check_cancel(&request.cancel)?;
            let rgba = picture(base)?;
            shape = [rgba.width(), rgba.height()];
            let nearest = ratio_value(nearest_ratio(model, shape)).unwrap_or(1.0);
            if mask_edit {
                let mask = picture(request.mask.as_deref().unwrap_or_default())?;
                let mask = image::imageops::resize(&mask, rgba.width(), rgba.height(), FilterType::Nearest);
                let (base, base_window) = pad_to_ratio(&rgba, nearest, None);
                let (mask, _) = pad_to_ratio(&mask, nearest, Some(image::Rgba([0, 0, 0, 255])));
                let (base, mask) = mask_pair(&base, &mask)?;
                used += base.len() + mask.len();
                images.push(marked_item(&base, "base_image"));
                images.push(marked_item(&mask, "mask"));
                window = base_window;
            } else if columns > 0 || explicit {
                // A sheet's cells are cut by the placement, and a chosen ratio is the user's own
                // framing: the selection goes unpadded.
                let budget = if request.references.is_empty() { INPUT_BUDGET } else { INPUT_BUDGET * 2 / 3 };
                let (mime, bytes) = fit(&rgba, 4096, budget, false)?;
                used += bytes.len();
                images.push(image_item(mime, &bytes));
            } else {
                let (padded, padded_window) = pad_to_ratio(&rgba, nearest, None);
                let budget = if request.references.is_empty() { INPUT_BUDGET } else { INPUT_BUDGET * 2 / 3 };
                let (mime, bytes) = fit(&padded, 4096, budget, false)?;
                used += bytes.len();
                images.push(image_item(mime, &bytes));
                window = padded_window;
            }
        }
        let room = 14usize.saturating_sub(images.len());
        let references: Vec<&Vec<u8>> = request.references.iter().take(room).collect();
        for (index, reference) in references.iter().enumerate() {
            check_cancel(&request.cancel)?;
            let left = references.len() - index;
            let budget = (INPUT_BUDGET.saturating_sub(used) / left).max(64 << 10);
            let (mime, bytes) = fit(&picture(reference)?, 2048, budget, false)?;
            used += bytes.len();
            if used > INPUT_BUDGET {
                return Err("The reference images are too large together; remove some and try again.".into());
            }
            images.push(image_item(mime, &bytes));
        }
        let prompt =
            if columns > 0 { sheet_prompt(columns, frames, request.prompt.trim(), request.reference.is_some()) } else { request.prompt.trim().to_owned() };
        let mut input = Vec::new();
        if mask_edit {
            // Google's hard-mask example lists the base, then the mask, then the instruction.
            input.extend(images);
            input.push(text_item(&prompt));
        } else {
            input.push(text_item(&prompt));
            input.extend(images);
            if !options.video_url.is_empty() {
                input.push(json!({"type": "video", "uri": options.video_url, "mime_type": "video/mp4"}));
            }
        }
        let png_output = options.png || request.background == "transparent";
        let mut format =
            json!({"type": "image", "image_size": tier(model, &request.resolution), "mime_type": if png_output { "image/png" } else { "image/jpeg" }});
        if !mask_edit {
            format["aspect_ratio"] = json!(requested_ratio(model, &request.ratio, shape));
        }
        if model == NB3 && ["opaque", "transparent"].contains(&request.background.as_str()) {
            format["background"] = json!(request.background);
        }
        let mut body = Self::body(request, model, Value::Array(input), format, thinking(model, &options.thinking));
        if mask_edit {
            body["response_modalities"] = json!(["text", "image"]);
        }
        if let Some(tools) = search_tools(model, &options.search) {
            body["tools"] = tools;
        }
        if !options.previous_interaction.is_empty() {
            body["previous_interaction_id"] = json!(options.previous_interaction);
        }
        let doing = if columns > 0 { format!("Drawing a {frames}-frame animation with {label}") } else { format!("Generating with {label}") };
        let out = self.run(&body, request, key, events, &doing)?;
        let count = out.pictures.len();
        let mut results = Vec::new();
        for (index, (mime, bytes)) in out.pictures.into_iter().enumerate() {
            check_cancel(&request.cancel)?;
            let bytes = crop(&raster(&mime, bytes)?, window)?;
            let name = if count > 1 { format!("{label} · {}", index + 1) } else { label.to_owned() };
            results.push(result(bytes, if columns > 0 { format!("{label} animation") } else { name }, index as i32, false));
        }
        Ok(results)
    }

    /// Nano Banana 3's layered SVG: a design drawn from the prompt as editable SVG groups and text.
    fn google_svg(&self, request: &DirectRequest, key: &str, events: &Sender<DirectEvent>) -> Result<Vec<DirectImage>, String> {
        let ratio = requested_ratio(NB3, &request.ratio, request.input_size);
        let format = json!({"type": "image", "aspect_ratio": ratio, "image_size": tier(NB3, &request.resolution)});
        let mut config = thinking(NB3, &request.google.thinking).unwrap_or_else(|| json!({}));
        config["image_config"] = json!({"task": "svg_layering"});
        let mut body = Self::body(request, NB3, json!(request.prompt.trim()), format, Some(config));
        body["response_modalities"] = json!(["text", "image"]);
        let out = self.run(&body, request, key, events, "Drawing a layered SVG with Nano Banana 3")?;
        let mut preview = None;
        for (mime, bytes) in out.pictures {
            if mime.contains("svg") {
                let text = std::str::from_utf8(&bytes).map_err(|_| "Google AI Studio returned an unreadable SVG.".to_owned())?;
                if !text.contains("<svg") {
                    return Err("Google AI Studio returned an SVG without drawing.".into());
                }
                return Ok(vec![result(bytes, "Nano Banana 3 layered SVG", 0, true)]);
            }
            if preview.is_none() {
                preview = Some((mime, bytes));
            }
        }
        let (mime, bytes) = preview.ok_or("Google AI Studio returned no SVG.")?;
        progress(events, "Google AI Studio returned only the flattened preview; opening it.");
        Ok(vec![result(raster(&mime, bytes)?, "Nano Banana 3 SVG preview", 0, true)])
    }

    /// Nano Banana 3's upscaler: the selection alone (no prompt) to 2K, 4K or 8K. An input too
    /// small for 8K is taken to 2K first (two billed pictures), as Google requires.
    fn google_upscale(&self, request: &DirectRequest, key: &str, events: &Sender<DirectEvent>) -> Result<Vec<DirectImage>, String> {
        let base = request.reference.as_deref().ok_or("Select an area to upscale first.")?;
        let mut rgba = picture(base)?;
        let (width, height) = rgba.dimensions();
        if width < 16 || height < 16 {
            return Err("Upscaling needs an area of at least 16 x 16 pixels.".into());
        }
        let shape = f64::from(width) / f64::from(height);
        if !(0.125..=8.0).contains(&shape) {
            return Err("Upscaling takes shapes from 1:8 to 8:1; select a less elongated area.".into());
        }
        let target = request.google.upscale_size.as_str();
        let steps: &[&str] = if target == "8K" && patches(width, height) <= UPSCALE_8K_MIN_PATCHES { &["2K", "8K"] } else { std::slice::from_ref(&target) };
        let mut last = Vec::new();
        for (index, size) in steps.iter().enumerate() {
            check_cancel(&request.cancel)?;
            if index > 0 {
                progress(events, "Upscaled to 2K; now to 8K (a second billed picture)…");
                rgba = picture(&last)?;
            }
            let pixels = u64::from(rgba.width()) * u64::from(rgba.height());
            let side = if pixels > UPSCALE_MAX_PIXELS { (8192.0 * (rgba.width().max(rgba.height()) as f64) / (pixels as f64).sqrt()) as u32 } else { 16_384 };
            // Lossless when it fits, so the upscaler enlarges no compression artefacts.
            let lossless = if pixels <= UPSCALE_MAX_PIXELS { encode(&rgba, true).ok().filter(|(_, bytes)| bytes.len() <= INPUT_BUDGET) } else { None };
            let (mime, bytes) = match lossless {
                Some(encoded) => encoded,
                None => fit(&rgba, side, INPUT_BUDGET, rgba.pixels().any(|pixel| pixel.0[3] != u8::MAX))?,
            };
            let format = json!({"type": "image", "image_size": size, "mime_type": "image/png"});
            let body = Self::body(request, NB3, json!([image_item(mime, &bytes)]), format, Some(json!({"image_config": {"task": "upscale"}})));
            let out = self.run(&body, request, key, events, &format!("Upscaling to {size} with Nano Banana 3"))?;
            let (mime, bytes) = out.pictures.into_iter().next().ok_or("Google AI Studio returned no upscaled picture.")?;
            last = raster(&mime, bytes)?;
        }
        Ok(vec![result(last, format!("Nano Banana 3 upscale {target}"), 0, false)])
    }

    /// Nano Banana 3's layer separation: full-canvas registered layers, background first.
    fn google_layers(&self, request: &DirectRequest, key: &str, events: &Sender<DirectEvent>) -> Result<Vec<DirectImage>, String> {
        let base = request.reference.as_deref().ok_or("Layer separation needs a captured image.")?;
        let rgba = picture(base)?;
        let ratio = nearest_ratio(NB3, [rgba.width(), rgba.height()]);
        let (padded, window) = pad_to_ratio(&rgba, ratio_value(ratio).unwrap_or(1.0), None);
        let (mime, bytes) = fit(&padded, 4096, INPUT_BUDGET, false)?;
        let count = request.google.layer_count.clamp(*LAYER_COUNTS.start(), *LAYER_COUNTS.end());
        let named = names(&request.google.layer_names);
        let prompt = layer_prompt(count, &named, &request.prompt);
        let format = json!({"type": "image", "aspect_ratio": ratio, "mime_type": "image/png", "image_size": tier(NB3, &request.resolution)});
        let body = Self::body(request, NB3, json!([text_item(&prompt), image_item(mime, &bytes)]), format, Some(json!({"thinking_level": "high"})));
        let out = self.run(&body, request, key, events, &format!("Separating {count} layers with Nano Banana 3"))?;
        let mut results = Vec::new();
        for (index, (mime, bytes)) in out.pictures.into_iter().enumerate() {
            check_cancel(&request.cancel)?;
            let name = match index {
                0 => "Layer 0 · background".to_owned(),
                _ => match named.get(index - 1) {
                    Some(name) => format!("Layer {index} · {name}"),
                    None => format!("Layer {index}"),
                },
            };
            results.push(result(crop(&raster(&mime, bytes)?, window)?, name, index as i32, false));
        }
        Ok(results)
    }

    /// Nano Banana 3's analysis tools: object cutouts, a metric depth map (and its grayscale),
    /// surface normals and instance segmentation, all registered to the selection.
    fn google_extract(&self, request: &DirectRequest, key: &str, events: &Sender<DirectEvent>) -> Result<Vec<DirectImage>, String> {
        let base = request.reference.as_deref().ok_or("Select an area to extract from first.")?;
        let rgba = picture(base)?;
        let ratio = nearest_ratio(NB3, [rgba.width(), rgba.height()]);
        let (padded, window) = pad_to_ratio(&rgba, ratio_value(ratio).unwrap_or(1.0), None);
        let (mime, bytes) = fit(&padded, 4096, INPUT_BUDGET, false)?;
        let padded_item = image_item(mime, &bytes);
        let size = tier(NB3, &request.resolution);
        let options = &request.google;
        let config = |level: &str| thinking(NB3, level);
        let mut results = Vec::new();
        match options.extract.as_str() {
            "objects" => {
                let mut objects = names(&options.objects);
                if objects.is_empty() {
                    objects.push("main subject".into());
                }
                // A centred cutout gets its own canvas, so it needs no padding to crop away.
                let plain_item = if options.centered {
                    let (mime, bytes) = fit(&rgba, 4096, INPUT_BUDGET, false)?;
                    Some(image_item(mime, &bytes))
                } else {
                    None
                };
                for (index, object) in objects.iter().enumerate() {
                    check_cancel(&request.cancel)?;
                    let format = json!({"type": "image", "aspect_ratio": ratio, "mime_type": "image/png", "background": "transparent", "image_size": size});
                    let item = plain_item.clone().unwrap_or_else(|| padded_item.clone());
                    let body = Self::body(request, NB3, json!([text_item(&cutout_prompt(object, options.centered)), item]), format, config(&options.thinking));
                    let out = self.run(&body, request, key, events, &format!("Cutting out {object} ({} of {})", index + 1, objects.len()))?;
                    let (mime, bytes) = out.pictures.into_iter().next().ok_or("Google AI Studio returned no cutout.")?;
                    let bytes = raster(&mime, bytes)?;
                    let bytes = if options.centered { bytes } else { crop(&bytes, window)? };
                    results.push(result(bytes, format!("Cutout · {object}"), index as i32 + 1, options.centered));
                }
            }
            kind => {
                let (prompt, name, level) = match kind {
                    "depth" => (DEPTH_PROMPT.to_owned(), "Depth map (metric colors)", options.thinking.as_str()),
                    "normals" => (NORMALS_PROMPT.to_owned(), "Surface normals (camera space)", options.thinking.as_str()),
                    _ => (segmentation_prompt(&names(&options.objects)), "Instance segmentation", "high"),
                };
                let format = json!({"type": "image", "aspect_ratio": ratio, "mime_type": "image/png", "background": "opaque", "image_size": size});
                let body = Self::body(request, NB3, json!([text_item(&prompt), padded_item]), format, config(level));
                let out = self.run(&body, request, key, events, &format!("Making the {} with Nano Banana 3", name.to_lowercase()))?;
                let (mime, bytes) = out.pictures.into_iter().next().ok_or("Google AI Studio returned no map.")?;
                let bytes = crop(&raster(&mime, bytes)?, window)?;
                if kind == "depth" && options.gray_depth {
                    results.push(result(gray_depth(&bytes)?, "Depth (grayscale, near is light)", 1, false));
                }
                results.insert(0, result(bytes, name, 0, false));
            }
        }
        Ok(results)
    }

    /// Check a Google key: the model list must answer. Returns the Nano Banana models it lists.
    pub(super) fn google_models(&self, key: &str, page: u32) -> Result<Vec<&'static str>, String> {
        let response = self
            .client
            .get(format!("{}/models?pageSize={page}", self.google))
            .header("x-goog-api-key", key)
            .timeout(Duration::from_secs(30))
            .send()
            .map_err(|_| format!("Could not reach {PROVIDER}. Check your connection."))?;
        let status = response.status();
        let bytes = read_response(response, MAX_JSON)?;
        let data: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
        if !status.is_success() {
            return Err(provider_error(PROVIDER, status.as_u16(), &data, key));
        }
        let listed: Vec<&str> =
            data.get("models").and_then(Value::as_array).into_iter().flatten().filter_map(|model| model.get("name").and_then(Value::as_str)).collect();
        Ok([NB3, "gemini-nano-banana-2.1", "gemini-3.1-flash-image", "gemini-3-pro-image"]
            .into_iter()
            .filter(|model| listed.iter().any(|name| name.strip_prefix("models/").unwrap_or(name) == *model))
            .map(label)
            .collect())
    }
}

/// Read a Google JSON reply (its pictures inline), turning an error status into a message.
fn google_json(builder: RequestBuilder, key: &str) -> Result<Value, String> {
    let response = builder.send().map_err(|_| format!("{PROVIDER}: HTTPS request failed or timed out. Check your connection."))?;
    let status = response.status();
    let bytes = read_response(response, MAX_RESPONSE)?;
    let data: Value = serde_json::from_slice(&bytes).map_err(|_| format!("{PROVIDER}: returned an invalid JSON response (HTTP {}).", status.as_u16()))?;
    if !status.is_success() {
        return Err(provider_error(PROVIDER, status.as_u16(), &data, key));
    }
    Ok(data)
}

#[cfg(test)]
mod tests {
    use super::super::tests::{Step, keys, mock, request, step};
    use super::*;

    fn solid(width: u32, height: u32, rgba: [u8; 4]) -> Vec<u8> {
        let image = Image::from_u8(width, height, ChannelLayout::Rgba, rgba.repeat((width * height) as usize)).expect("solid fixture");
        photocraft_codecs::encode(&image, Format::Png, &EncodeOptions::default()).expect("solid PNG")
    }

    fn finished(pictures: &[(&str, Vec<u8>)], text: &str) -> Value {
        let mut content: Vec<Value> = pictures.iter().map(|(mime, bytes)| json!({"type": "image", "mime_type": mime, "data": BASE64.encode(bytes)})).collect();
        if !text.is_empty() {
            content.push(json!({"type": "text", "text": text, "annotations": [{"type": "url_citation", "url": "https://example.com/source", "title": "Example source"}]}));
        }
        json!({"id": "v1_test-interaction", "object": "interaction", "status": "completed", "steps": [{"type": "thought", "summary": []}, {"type": "model_output", "content": content}]})
    }

    fn google_request(operation: &str, model: &str) -> DirectRequest {
        let mut request = request();
        request.operation = operation.into();
        request.model = model.into();
        request.google.keep_history = true;
        request.google.thinking = "medium".into();
        request
    }

    fn body(captured: &super::super::tests::Captured) -> Value {
        serde_json::from_slice(&captured.body).expect("request JSON")
    }

    #[test]
    fn nano_banana_3_edits_pad_to_a_ratio_crop_back_and_report_the_interaction() {
        let wide = solid(40, 20, [200, 40, 40, 255]);
        // Google draws the 16:9 it was asked for.
        let (backend, audit, server) = mock(|_| {
            vec![Step {
                method: "POST",
                path: "/v1beta/interactions",
                status: 200,
                body: serde_json::to_vec(&finished(&[("image/png", solid(64, 36, [10, 20, 30, 255]))], "Done.")).expect("JSON"),
            }]
        });
        let mut request = google_request("remix", "nano-banana-3");
        request.reference = Some(wide);
        request.input_size = [40, 20];
        request.resolution = "2K".into();
        request.google.search = "web_image".into();
        let (events, received) = mpsc::channel();
        let output = backend.generate(&request, &keys(), &events).expect("Nano Banana 3 mock");
        server.join().expect("mock server");
        let call = audit.recv().expect("interaction request");
        assert!(call.headers.to_lowercase().contains("x-goog-api-key: test-only-google"));
        assert!(call.headers.to_lowercase().contains("api-revision: 2026-05-20"));
        assert!(!call.line.contains("test-only-google"), "the key never travels in the address");
        let sent = body(&call);
        assert_eq!(sent["model"], "gemini-nano-banana-3");
        assert_eq!(sent["input"][0]["type"], "text");
        assert_eq!(sent["input"][1]["type"], "image");
        assert_eq!(sent["input"][1]["mime_type"], "image/jpeg", "an opaque reference goes as JPEG");
        // 40 x 20 is 2:1, between 16:9 and 21:9: the nearer, 16:9, pads it a little taller.
        assert_eq!(sent["response_format"]["aspect_ratio"], "16:9");
        assert_eq!(sent["response_format"]["image_size"], "2K");
        assert_eq!(sent["generation_config"]["thinking_level"], "medium");
        assert_eq!(sent["tools"][0]["search_types"], json!(["web_search", "image_search"]));
        assert!(sent.get("store").is_none() && sent.get("previous_interaction_id").is_none());
        let sent_image = picture(&BASE64.decode(sent["input"][1]["data"].as_str().expect("data")).expect("base64")).expect("sent image");
        assert_eq!(sent_image.width(), 40);
        assert!((f64::from(sent_image.width()) / f64::from(sent_image.height()) - 16.0 / 9.0).abs() < 0.05);
        // The 64 x 36 result is cropped back to the 2:1 window it was padded from.
        let placed = picture(&output[0].bytes).expect("result");
        assert!((f64::from(placed.width()) / f64::from(placed.height()) - 2.0).abs() < 0.1, "{:?}", placed.dimensions());
        let notes: Vec<_> =
            received.try_iter().filter_map(|event| if let DirectEvent::Interaction { id, text } = event { Some((id, text)) } else { None }).collect();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].0, "v1_test-interaction");
        assert!(notes[0].1.contains("Done.") && notes[0].1.contains("https://example.com/source"));
    }

    #[test]
    fn hard_mask_edits_send_a_marked_png_base_and_mask_of_one_size() {
        let (backend, audit, server) = mock(|_| {
            vec![Step {
                method: "POST",
                path: "/v1beta/interactions",
                status: 200,
                body: serde_json::to_vec(&finished(&[("image/jpeg", fixture_jpeg())], "")).expect("JSON"),
            }]
        });
        let mut request = google_request("remix", "nano-banana-3");
        request.reference = Some(solid(30, 20, [90, 120, 150, 255]));
        let mut mask = vec![0u8; 30 * 20];
        for y in 5..15 {
            for x in 10..20 {
                mask[y * 30 + x] = 255;
            }
        }
        let mask = Image::from_u8(30, 20, ChannelLayout::Gray, mask).expect("mask");
        request.mask = Some(photocraft_codecs::encode(&mask, Format::Png, &EncodeOptions::default()).expect("mask PNG"));
        request.google.hard_mask = true;
        request.google.previous_interaction = "v1_previous".into();
        let (events, _) = mpsc::channel();
        assert_eq!(backend.generate(&request, &keys(), &events).expect("mask edit").len(), 1);
        server.join().expect("mock server");
        let sent = body(&audit.recv().expect("interaction"));
        assert_eq!(sent["input"][0]["annotations"][0]["reference_type"], "base_image");
        assert_eq!(sent["input"][1]["annotations"][0]["reference_type"], "mask");
        assert_eq!(sent["input"][2]["type"], "text", "the instruction follows the images");
        assert_eq!(sent["response_modalities"], json!(["text", "image"]));
        assert!(sent["response_format"].get("aspect_ratio").is_none());
        assert_eq!(sent["previous_interaction_id"], "v1_previous");
        let decode = |index: usize| picture(&BASE64.decode(sent["input"][index]["data"].as_str().expect("data")).expect("base64")).expect("PNG");
        let (base, mask) = (decode(0), decode(1));
        assert_eq!(base.dimensions(), mask.dimensions());
        assert!(base.width().min(base.height()) >= 512);
        assert!(mask.pixels().all(|pixel| pixel.0[0] == 0 || pixel.0[0] == 255), "a hard mask is black and white");
        assert!(mask.pixels().any(|pixel| pixel.0[0] == 255) && mask.get_pixel(0, 0).0[0] == 0);
    }

    fn fixture_jpeg() -> Vec<u8> {
        let image = Image::from_u8(16, 16, ChannelLayout::Rgb, [120, 80, 40].repeat(256)).expect("JPEG fixture");
        photocraft_codecs::encode(&image, Format::Jpeg, &EncodeOptions::default()).expect("JPEG")
    }

    #[test]
    fn upscaling_a_small_area_to_8k_goes_through_2k_without_a_prompt() {
        let (backend, audit, server) = mock(|_| {
            vec![
                Step {
                    method: "POST",
                    path: "/v1beta/interactions",
                    status: 200,
                    body: serde_json::to_vec(&finished(&[("image/png", solid(96, 64, [1, 2, 3, 255]))], "")).expect("JSON"),
                },
                Step {
                    method: "POST",
                    path: "/v1beta/interactions",
                    status: 200,
                    body: serde_json::to_vec(&finished(&[("image/png", solid(192, 128, [1, 2, 3, 255]))], "")).expect("JSON"),
                },
            ]
        });
        let mut request = google_request("upscale", "nano-banana-3");
        request.reference = Some(solid(48, 32, [1, 2, 3, 255]));
        request.google.upscale_size = "8K".into();
        let (events, _) = mpsc::channel();
        let output = backend.generate(&request, &keys(), &events).expect("two-step upscale");
        server.join().expect("mock server");
        assert_eq!(picture(&output[0].bytes).expect("8K result").dimensions(), (192, 128));
        let calls: Vec<_> = audit.try_iter().map(|call| body(&call)).collect();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0]["response_format"]["image_size"], "2K");
        assert_eq!(calls[1]["response_format"]["image_size"], "8K");
        for sent in &calls {
            assert_eq!(sent["generation_config"]["image_config"]["task"], "upscale");
            assert!(sent["response_format"].get("aspect_ratio").is_none(), "upscaling refuses an aspect ratio");
            assert!(sent["input"].as_array().expect("input").iter().all(|item| item["type"] == "image"), "upscaling refuses a prompt");
        }
        let second = picture(&BASE64.decode(calls[1]["input"][0]["data"].as_str().expect("data")).expect("base64")).expect("2K input");
        assert_eq!(second.dimensions(), (96, 64), "the 2K result feeds the 8K step");
        assert!(calls.iter().all(|sent| sent["input"][0]["mime_type"] == "image/png"), "the upscaler gets lossless input");
    }

    #[test]
    fn layer_separation_asks_for_registered_layers_and_names_them_in_order() {
        let layers = [("image/png", solid(64, 64, [9, 9, 9, 255])), ("image/png", solid(64, 64, [0, 0, 0, 0])), ("image/png", solid(64, 64, [200, 0, 0, 128]))];
        let (backend, audit, server) =
            mock(|_| vec![Step { method: "POST", path: "/v1beta/interactions", status: 200, body: serde_json::to_vec(&finished(&layers, "")).expect("JSON") }]);
        let mut request = google_request("layers", "nano-banana-3");
        request.reference = Some(solid(32, 32, [9, 9, 9, 255]));
        request.google.layer_count = 3;
        request.google.layer_names = "sofa, lamp".into();
        request.prompt = "Keep the rug with the floor".into();
        let (events, _) = mpsc::channel();
        let output = backend.generate(&request, &keys(), &events).expect("layers");
        server.join().expect("mock server");
        assert_eq!(output.iter().map(|image| image.name.as_str()).collect::<Vec<_>>(), ["Layer 0 · background", "Layer 1 · sofa", "Layer 2 · lamp"]);
        assert_eq!(output.iter().map(|image| image.z_index).collect::<Vec<_>>(), [0, 1, 2]);
        let sent = body(&audit.recv().expect("interaction"));
        let prompt = sent["input"][0]["text"].as_str().expect("prompt");
        assert!(prompt.contains("exactly 3") && prompt.contains("Layer 1: sofa") && prompt.contains("Keep the rug with the floor"), "{prompt}");
        assert_eq!(sent["generation_config"]["thinking_level"], "high");
        assert_eq!(sent["response_format"]["mime_type"], "image/png");
        assert!(sent["response_format"].get("background").is_none(), "a transparent background would clear layer 0");
    }

    #[test]
    fn cutouts_run_one_request_per_object_in_place_or_centred_on_their_own_canvas() {
        let (backend, audit, server) = mock(|_| {
            (0..2)
                .map(|_| Step {
                    method: "POST",
                    path: "/v1beta/interactions",
                    status: 200,
                    body: serde_json::to_vec(&finished(&[("image/png", solid(64, 64, [0, 200, 0, 255]))], "")).expect("JSON"),
                })
                .collect()
        });
        let mut request = google_request("extract", "nano-banana-3");
        request.reference = Some(solid(48, 32, [5, 5, 5, 255]));
        request.google.extract = "objects".into();
        request.google.objects = "chair\nlamp".into();
        request.google.centered = true;
        let (events, _) = mpsc::channel();
        let output = backend.generate(&request, &keys(), &events).expect("cutouts");
        server.join().expect("mock server");
        assert_eq!(output.len(), 2);
        assert!(output.iter().all(|image| image.separate), "centred cutouts open on their own canvases");
        assert_eq!(picture(&output[0].bytes).expect("cutout").dimensions(), (64, 64), "a centred cutout is not cropped");
        let calls: Vec<_> = audit.try_iter().map(|call| body(&call)).collect();
        assert!(calls[0]["input"][0]["text"].as_str().expect("prompt").contains("only the chair"));
        assert!(calls[1]["input"][0]["text"].as_str().expect("prompt").contains("Center the isolated object"));
        assert_eq!(calls[0]["response_format"]["background"], "transparent");
    }

    #[test]
    fn depth_maps_also_come_back_as_grayscale_near_light_far_dark() {
        // Left half black (0 m), right half white (the sky).
        let mut pixels = Vec::new();
        for _ in 0..8 {
            for x in 0..8 {
                pixels.extend(if x < 4 { [0, 0, 0, 255] } else { [255, 255, 255, 255] });
            }
        }
        let map =
            photocraft_codecs::encode(&Image::from_u8(8, 8, ChannelLayout::Rgba, pixels).expect("map"), Format::Png, &EncodeOptions::default()).expect("PNG");
        let (backend, _audit, server) = mock(|_| {
            vec![Step {
                method: "POST",
                path: "/v1beta/interactions",
                status: 200,
                body: serde_json::to_vec(&finished(&[("image/png", map)], "")).expect("JSON"),
            }]
        });
        let mut request = google_request("extract", "nano-banana-3");
        request.reference = Some(solid(8, 8, [5, 5, 5, 255]));
        request.google.extract = "depth".into();
        request.google.gray_depth = true;
        let (events, _) = mpsc::channel();
        let output = backend.generate(&request, &keys(), &events).expect("depth");
        server.join().expect("mock server");
        assert_eq!(output.len(), 2);
        let gray = decode_bounded(&output[1].bytes).expect("grayscale depth");
        assert!(gray.get(0, 0, 0) > 0.99, "nearest is white");
        assert!(gray.get(7, 0, 0) < 0.01, "the sky is black");
        assert!((depth_of([255, 0, 0]) - 0.8).abs() < 1e-9 && depth_of([255, 255, 255]).is_infinite());
        assert!(depth_of([0, 255, 0]) < depth_of([0, 0, 255]), "green is nearer than blue");
    }

    #[test]
    fn layered_svg_returns_the_svg_to_open_as_its_own_document() {
        let svg = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 30 40"><g id="sky"><rect width="30" height="40" fill="#8cf"/></g><text x="2" y="20">Hi</text></svg>"##.to_vec();
        let (backend, audit, server) = mock(|_| {
            vec![Step {
                method: "POST",
                path: "/v1beta/interactions",
                status: 200,
                body: serde_json::to_vec(&finished(&[("image/png", solid(30, 40, [1, 1, 1, 255])), ("image/svg+xml", svg.clone())], "")).expect("JSON"),
            }]
        });
        let mut request = google_request("remix", "nano-banana-3");
        request.reference = None;
        request.ratio = "3:4".into();
        request.google.svg = true;
        let (events, _) = mpsc::channel();
        let output = backend.generate(&request, &keys(), &events).expect("SVG");
        server.join().expect("mock server");
        assert_eq!(output.len(), 1);
        assert!(output[0].separate);
        assert_eq!(output[0].bytes, svg);
        let sent = body(&audit.recv().expect("interaction"));
        assert_eq!(sent["generation_config"]["image_config"]["task"], "svg_layering");
        assert!(sent["input"].is_string(), "SVG layering takes the prompt as text");
        assert_eq!(sent["response_format"]["aspect_ratio"], "3:4");
        assert!(sent.get("tools").is_none());
    }

    #[test]
    fn errors_keys_and_unfinished_interactions_are_reported_safely() {
        let (backend, _audit, server) = mock(|_| {
            vec![
                Step {
                    method: "POST",
                    path: "/v1beta/interactions",
                    status: 400,
                    body: br#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#.to_vec(),
                },
                step("POST", "/v1beta/interactions", json!({"id": "v1_slow", "status": "in_progress"})),
                step(
                    "GET",
                    "/v1beta/interactions/v1_slow",
                    json!({"id": "v1_slow", "status": "failed", "errors": [{"code": "x", "message": "Safety filter."}]}),
                ),
                step(
                    "GET",
                    "/v1beta/models?pageSize=1000",
                    json!({"models": [{"name": "models/gemini-nano-banana-3"}, {"name": "models/gemini-3-pro-image"}, {"name": "models/other"}]}),
                ),
            ]
        });
        let request = google_request("remix", "nano-banana-3");
        let (events, _) = mpsc::channel();
        let Err(denied) = backend.generate(&request, &keys(), &events) else { panic!("a bad key must fail") };
        assert!(denied.contains("authentication failed") && !denied.contains("test-only-google"), "{denied}");
        let Err(failed) = backend.generate(&request, &keys(), &events) else { panic!("a failed interaction must fail") };
        assert!(failed.contains("failed") && failed.contains("Safety filter."), "{failed}");
        assert_eq!(backend.google_models("test-only-google", 1000).expect("model list"), ["Nano Banana 3", "Nano Banana Pro"]);
        server.join().expect("mock server");
    }

    #[test]
    fn the_key_test_lists_the_image_models_the_key_can_use() {
        let (backend, audit, server) = mock(|_| {
            vec![
                step(
                    "GET",
                    "/v1beta/models?pageSize=1000",
                    json!({"models": [{"name": "models/gemini-nano-banana-3"}, {"name": "models/gemini-3.1-flash-image"}]}),
                ),
                step("GET", "/v1beta/models?pageSize=1000", json!({"models": [{"name": "models/gemini-embedding"}]})),
            ]
        });
        assert_eq!(
            backend.key_answer("google", "test-only-google").expect("models"),
            "Google AI Studio key works. Image models: Nano Banana 3, Nano Banana 2."
        );
        assert!(backend.key_answer("google", "test-only-google").expect("no image model").contains("lists no Nano Banana image model"));
        server.join().expect("mock server");
        let call = audit.recv().expect("model list");
        assert!(call.headers.to_lowercase().contains("x-goog-api-key: test-only-google") && !call.line.contains("test-only-google"));
        assert!(backend.key_answer("byteplus", "test-only-byteplus").expect("BytePlus").contains("no free check"));
        assert!(backend.key_answer("openai", "test-only-openai").is_err());
    }

    #[test]
    fn requests_are_checked_before_anything_is_sent() {
        let mut request = google_request("remix", "google-nano-banana-pro");
        request.background = "transparent".into();
        assert!(validate(&request).is_err(), "only Nano Banana 3 draws transparency");
        request.background = "auto".into();
        request.google.svg = true;
        assert!(validate(&request).is_err(), "layered SVG is Nano Banana 3's");
        let mut request = google_request("remix", "nano-banana-3");
        request.google.video_url = "https://example.com/video.mp4".into();
        assert!(validate(&request).is_err());
        request.google.video_url = "https://www.youtube.com/watch?v=abc123".into();
        assert!(validate(&request).is_ok());
        request.google.animation_frames = 5;
        assert!(validate(&request).is_err());
        request.google.animation_frames = 9;
        request.google.previous_interaction = "../escape".into();
        assert!(validate(&request).is_err());
        request.google.previous_interaction = "v1_ok".into();
        request.google.keep_history = false;
        assert!(validate(&request).is_err(), "a continued edit needs the stored interaction");
        let mut request = google_request("extract", "nano-banana-3");
        request.google.extract = "objects".into();
        request.google.objects = (0..11).map(|n| format!("thing {n}")).collect::<Vec<_>>().join(",");
        assert!(validate(&request).is_err());
        assert_eq!(nearest_ratio(NB3, [1000, 1000]), "1:1");
        assert_eq!(nearest_ratio(NB3, [3000, 1000]), "21:9");
        assert_eq!(nearest_ratio("gemini-3-pro-image", [8000, 1000]), "21:9", "Pro has no 8:1");
        assert_eq!(nearest_ratio(NB3, [8000, 1000]), "8:1");
        assert_eq!(mask_size(100, 50), (1024, 512));
        assert_eq!(mask_size(4000, 4000), (2048, 2048));
        let (padded, window) = pad_to_ratio(&Rgba::from_pixel(40, 20, image::Rgba([1, 2, 3, 255])), 1.0, None);
        assert_eq!(padded.dimensions(), (40, 40));
        assert_eq!(window, [0.0, 0.25, 1.0, 0.75]);
    }
}
