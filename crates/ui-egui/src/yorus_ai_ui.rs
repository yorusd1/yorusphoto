//! Native YorusAi Direct controls and selection-safe provider results.
//! Provider networking and credentials belong to the desktop service. Keys and image bytes
//! are runtime-only; the saved UI state contains ordinary operation preferences.

use crate::PhotocraftApp;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use photocraft_codecs::{ChannelLayout, DecodeOptions, EncodeOptions, Format, Image, Limits, SampleType};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc::{self, Receiver, Sender, TryRecvError},
};

const MAX_REFS: usize = 13;
const MAX_REFERENCE_BYTES: usize = 64 << 20;
/// Google AI Studio runs the `nano-banana-3` and `google-…` models; the others run at Replicate
/// (and Seedream 5.5 at BytePlus ModelArk).
const MODELS: &[(&str, &str)] = &[
    ("nano-banana-3", "Nano Banana 3 · Google"),
    ("google-nano-banana-2.1", "Nano Banana 2.1 · Google"),
    ("google-nano-banana-2", "Nano Banana 2 · Google"),
    ("google-nano-banana-pro", "Nano Banana Pro · Google"),
    ("nano-banana-2.1", "Nano Banana 2.1 · Replicate"),
    ("ideogram-4-5-precise-edit", "Ideogram 4.5 Precise Edit"),
    ("flux-3", "FLUX 3"),
    ("seedream-5.5", "Seedream 5.5"),
];
const NB3: &str = "nano-banana-3";
/// Google's image ratios; Nano Banana Pro draws neither the 1:4 and 1:8 strips nor their wide twins.
const GOOGLE_RATIOS: &[&str] = &["auto", "1:1", "16:9", "21:9", "3:2", "4:3", "5:4", "4:5", "3:4", "9:16", "2:3", "4:1", "1:4", "8:1", "1:8"];
/// Nano Banana 3's price per picture at each size at Google AI Studio (USD).
const NB3_PRICES: &[(&str, f64)] = &[("1K", 0.0336), ("2K", 0.0504), ("4K", 0.113), ("8K", 0.3402)];
/// A hard-mask edit also sends this much of the surroundings (a fraction of the selection's size
/// on each side) so the model sees the context; only the selection may change.
const MASK_MARGIN: f64 = 0.25;
/// The API key test's picture: one 1K Nano Banana 3 image.
const TEST_PROMPT: &str = "A single ripe banana on a plain white table, soft studio light, photographic.";
/// Saved choices from earlier builds and what they become: Seedream 5 Pro was replaced by
/// Seedream 5.5; GPT Image through an OpenAI API key was removed (Codex keeps its own image
/// generation through the ChatGPT account).
const RETIRED_MODELS: &[(&str, &str)] = &[("seedream-5-pro", "seedream-5.5"), ("gpt-image-2", "nano-banana-2.1")];
/// Seedream 5.5 backgrounds: opaque keeps an edit's pixels solid; transparent asks for a PNG
/// with alpha (sprites, icons, VFX); auto lets the model decide.
const BACKGROUNDS: &[&str] = &["opaque", "transparent", "auto"];
/// Seedream 5.5 Layer Separation: the most images one request returns, base included.
pub const MAX_LAYER_IMAGES: u32 = 100;
const RATIOS: &[&str] = &["auto", "1:1", "16:9", "21:9", "3:2", "4:3", "5:4", "4:5", "3:4", "9:16", "2:3"];

pub struct DirectRequest {
    pub operation: String,
    pub model: String,
    pub prompt: String,
    pub ratio: String,
    pub resolution: String,
    pub quality: String,
    pub scale_factor: u32,
    pub reference: Option<Vec<u8>>,
    pub mask: Option<Vec<u8>>,
    pub references: Vec<Vec<u8>>,
    pub input_size: [u32; 2],
    /// Seedream 5.5 generation: `opaque`, `transparent` or `auto`.
    pub background: String,
    /// Seedream 5.5 Layer Separation: images to return at most (2..=100, base included).
    pub max_layers: u32,
    /// Seedream 5.5 Layer Separation: read the text on text layers (names them by it).
    pub text_layers: bool,
    /// Google AI Studio's options (Nano Banana 3 and the other Google image models).
    pub google: GoogleOptions,
    pub cancel: Arc<AtomicBool>,
}

/// What a Google AI Studio request asks for beyond the prompt, size and references.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct GoogleOptions {
    /// `minimal`, `medium` or `high` reasoning before drawing.
    pub thinking: String,
    /// Google Search grounding: `off`, `web`, or `web_image` (web and image search).
    pub search: String,
    /// Lossless PNG output instead of JPEG (transparency always returns PNG).
    pub png: bool,
    /// Nano Banana 3's hard mask: only the mask's white pixels may change.
    pub hard_mask: bool,
    /// Let Google keep the request so a follow-up can continue it.
    pub keep_history: bool,
    /// Continue this earlier interaction (multi-turn editing).
    pub previous_interaction: String,
    /// A public YouTube video as input.
    pub video_url: String,
    /// Draw a flipbook sheet of 4, 9 or 16 frames (0: a still picture).
    pub animation_frames: u32,
    /// Nano Banana 3's layered SVG, drawn from the prompt.
    pub svg: bool,
    /// Upscale to `2K`, `4K` or `8K`.
    pub upscale_size: String,
    /// Layer separation: layers to return, background included (2..=8), and their names.
    pub layer_count: u32,
    pub layer_names: String,
    /// Extract `objects` (cutouts), `depth`, `normals` or `segmentation`.
    pub extract: String,
    /// The objects to cut out or segment, one per line.
    pub objects: String,
    /// Cutouts centred on their own canvases instead of kept in place.
    pub centered: bool,
    /// A depth map also as grayscale (near light, far dark).
    pub gray_depth: bool,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct DirectBounds {
    pub normalized: Option<[f64; 4]>,
    pub absolute: Option<[f64; 4]>,
    pub package_size: Option<[u32; 2]>,
}

#[derive(Default)]
pub struct DirectImage {
    pub bytes: Vec<u8>,
    pub name: String,
    pub z_index: i32,
    /// Informational only. The provider service expands decomposition parts into full
    /// input-size transparent frames, keeping the captured rectangle and mask unchanged.
    pub bounds: Option<DirectBounds>,
    /// Opens as its own document at its own size (a centred cutout, a layered SVG) instead of
    /// filling the captured area.
    pub separate: bool,
}

pub enum DirectEvent {
    Status(String),
    Completed(Vec<DirectImage>),
    Error(String),
    /// Google AI Studio's interaction id (empty when it was not kept) and the text its model
    /// returned with the picture, sources included.
    Interaction {
        id: String,
        text: String,
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize)]
pub struct DirectKeys {
    pub replicate: bool,
    pub byteplus: bool,
    pub google: bool,
}

pub type DirectGenerateFn = Box<dyn Fn(DirectRequest, Sender<DirectEvent>)>;
pub type DirectKeyStatusFn = Box<dyn Fn(Sender<Result<DirectKeys, String>>)>;
pub type DirectSaveKeyFn = Box<dyn Fn(String, String, Sender<Result<DirectKeys, String>>)>;
/// Check a saved provider key without generating: what it can use, or why it failed.
pub type DirectTestKeyFn = Box<dyn Fn(String, Sender<Result<String, String>>)>;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct State {
    pub open: bool,
    pub tab: String,
    pub model: String,
    pub prompt: String,
    pub ratio: String,
    pub resolution: String,
    pub quality: String,
    pub ideogram_quality: String,
    pub scale_factor: u32,
    pub layer_prompt: String,
    pub layer_resolution: String,
    /// Seedream 5.5 background for generation (`BACKGROUNDS`).
    pub background: String,
    /// Layer Separation: most images per request, base included.
    pub layer_max: u32,
    /// Layer Separation: read text layers' text.
    pub layer_text: bool,
    /// A result with more pixels than the selection enlarges the document instead of being
    /// scaled down (`ai.apply` `"fit":"grow"`); the layer keeps its place and size.
    pub grow_document: bool,
    pub new_canvas: bool,
    pub upscale_new_canvas: bool,
    pub width: u32,
    pub height: u32,
    pub status: String,
    pub error: bool,
    pub builder: PromptBuilder,
    /// Google AI Studio: reasoning (`minimal`, `medium`, `high`) and Search grounding (`off`,
    /// `web`, `web_image`).
    pub google_thinking: String,
    pub google_search: String,
    /// Google: lossless PNG output.
    pub google_png: bool,
    /// Nano Banana 3's hard mask: only the selected pixels may change.
    pub google_mask: bool,
    /// Google keeps each request so the next can continue it; `google_continue` does.
    pub google_keep: bool,
    pub google_continue: bool,
    /// Google output: `image`, `animation` (a flipbook sheet cut into frames) or `svg`.
    pub google_output: String,
    /// Frames of a Google animation: 4, 9 or 16.
    pub animation_frames: u32,
    /// A public YouTube video Google watches with the prompt.
    pub video_url: String,
    /// Upscaler: `crystal` (Replicate) or `nano-banana-3` (Google), and its 2K/4K/8K size.
    pub upscale_engine: String,
    pub upscale_size: String,
    /// Layer separation: `seedream` (BytePlus) or `nano-banana-3` (Google), its layer count and
    /// names.
    pub layer_engine: String,
    pub layer_count: u32,
    pub layer_names: String,
    /// Extract: `objects`, `depth`, `normals` or `segmentation`, the objects, and centring.
    pub extract_kind: String,
    pub extract_objects: String,
    pub extract_centered: bool,
    /// Depth maps also come as grayscale.
    pub depth_gray: bool,
    /// Nano Banana 3's Layers and Extract picture size: 1K, 2K or 4K.
    pub tool_resolution: String,
}

impl Default for State {
    fn default() -> Self {
        Self {
            open: false,
            tab: "remix".into(),
            model: "nano-banana-2.1".into(),
            prompt: String::new(),
            ratio: "auto".into(),
            resolution: "1K".into(),
            quality: "high".into(),
            ideogram_quality: "medium".into(),
            scale_factor: 2,
            layer_prompt: String::new(),
            layer_resolution: "1K".into(),
            background: "opaque".into(),
            layer_max: 17,
            layer_text: false,
            grow_document: true,
            new_canvas: false,
            upscale_new_canvas: false,
            width: 1024,
            height: 1024,
            status: String::new(),
            error: false,
            builder: PromptBuilder::default(),
            google_thinking: "medium".into(),
            google_search: "off".into(),
            google_png: false,
            google_mask: false,
            google_keep: false,
            google_continue: false,
            google_output: "image".into(),
            animation_frames: 9,
            video_url: String::new(),
            upscale_engine: "crystal".into(),
            upscale_size: "4K".into(),
            layer_engine: "seedream".into(),
            layer_count: 4,
            layer_names: String::new(),
            extract_kind: "objects".into(),
            extract_objects: String::new(),
            extract_centered: false,
            depth_gray: true,
            tool_resolution: "2K".into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PromptBuilder {
    pub input: String,
    pub project: String,
    pub output: String,
    pub lighting: String,
    pub style: String,
    pub materials: String,
    pub atmosphere: String,
    pub style_reference: bool,
}

impl Default for PromptBuilder {
    fn default() -> Self {
        Self {
            input: "3D viewport".into(),
            project: "architectural project".into(),
            output: "photorealistic architectural visualization".into(),
            lighting: "soft daylight".into(),
            style: "contemporary".into(),
            materials: "preserve the original materials".into(),
            atmosphere: "natural and inviting".into(),
            style_reference: false,
        }
    }
}

struct Reference {
    name: String,
    bytes: Vec<u8>,
    size: [u32; 2],
    thumbnail: Option<egui::TextureHandle>,
}

struct Placement {
    target: Option<Value>,
    /// A new canvas's size; `None` opens each result at its own size.
    size: Option<[u32; 2]>,
    operation: String,
    /// A flipbook sheet to cut into frames: columns, rows and the frame count.
    grid: Option<[u32; 3]>,
}

/// What a request sends and where its results go.
struct CapturedInput {
    reference: Option<Vec<u8>>,
    mask: Option<Vec<u8>>,
    /// The reference's pixel size: the selection's own, or smaller for a big selection (the
    /// result still fills the whole selection).
    input_size: [u32; 2],
    /// The same area with the guide marks shown, when the reference leaves them out.
    guide: Option<Vec<u8>>,
    placement: Placement,
}

#[derive(Default)]
pub struct Runtime {
    events: Option<Receiver<DirectEvent>>,
    key_reply: Option<Receiver<Result<DirectKeys, String>>>,
    key_test: Option<Receiver<Result<String, String>>>,
    /// The last key test's answer, and whether it failed. Runtime only: never saved.
    key_message: Option<(String, bool)>,
    cancel: Option<Arc<AtomicBool>>,
    placement: Option<Placement>,
    pending: VecDeque<DirectImage>,
    references: Vec<Reference>,
    keys: DirectKeys,
    keys_loaded: bool,
    show_keys: bool,
    key_provider: String,
    key_input: String,
    /// Google AI Studio's last kept remix, which "Continue editing" builds on. Runtime only.
    last_interaction: String,
    /// What Google's model said with its last result, with its sources. Runtime only.
    notes: String,
    /// Remix's guide marks: the document and the layer whose marks show where an edit goes.
    /// Runtime only, since layer ids mean nothing in another session.
    guide: Option<(u64, u64)>,
}

impl Runtime {
    pub fn busy(&self) -> bool {
        self.events.is_some()
    }
    pub fn inspect(&self) -> Value {
        json!({"busy":self.busy(),"keys":self.keys,"keysLoaded":self.keys_loaded,
            "referenceCount":self.references.len(),"retainedResults":self.pending.len(),
            "canContinue":!self.last_interaction.is_empty(),"notes":self.notes,"guide":self.guide.map(|(_, layer)| layer)})
    }
}

impl Drop for Runtime {
    fn drop(&mut self) {
        if let Some(cancel) = &self.cancel {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

fn disabled_reason(app: &PhotocraftApp, operation: &str) -> Option<String> {
    if app.services.yorus_ai_generate.is_none() {
        return Some("YorusAi Direct requires the native desktop build".into());
    }
    if app.yorus_ai_runtime.busy() || app.codex_runtime.busy() {
        return Some("another AI operation is running; wait or stop it first".into());
    }
    if !app.yorus_ai_runtime.pending.is_empty() {
        return Some("place or discard retained provider results first".into());
    }
    let needs_source = operation != "remix" || !fresh_canvas(&app.ui.yorus_ai);
    if needs_source && app.session.active().is_none() {
        return Some("no document open; open an image or use remix mode canvas".into());
    }
    if needs_source
        && !["layers", "extract"].contains(&operation)
        && !app.session.active().is_some_and(|d| d.doc.selection.as_ref().is_some_and(|s| !s.content_bounds().intersect(&d.doc.bounds()).is_empty()))
    {
        return Some("no selection; select a nonempty area first".into());
    }
    let route = route(&app.ui.yorus_ai, operation, app.yorus_ai_runtime.keys);
    if !has_key(app.yorus_ai_runtime.keys, route) {
        return Some(format!("configure a {} API key in the YorusAi panel first", provider_name(route)));
    }
    None
}

/// Native shell commands merged with the engine registry for live MCP and embedded agents.
/// Enablement describes the current panel defaults; parameters may choose another model or
/// a fresh canvas. Credentials are deliberately absent from both metadata and parameters.
pub fn command_specs(app: &PhotocraftApp) -> Vec<Value> {
    let remix = r#"{"model":"nano-banana-3"|"google-nano-banana-2.1"|"google-nano-banana-2"|"google-nano-banana-pro"|"nano-banana-2.1"|"ideogram-4-5-precise-edit"|"flux-3"|"seedream-5.5"?,"prompt":string?,"mode":"selection"|"canvas"?,"ratio":"auto"|"1:1"|"16:9"|"21:9"|"3:2"|"4:3"|"5:4"|"4:5"|"3:4"|"9:16"|"2:3"|"4:1"|"1:4"|"8:1"|"1:8"? (model-dependent: the last four on Google's Nano Banana 3/2.1/2 only),"resolution":string? (Nano Banana 3:1K|2K|4K|8K; other Nano Banana:1K|2K|4K; Seedream:1K|1.5K|2K; FLUX:768sq|1k|1.5k|2k|4k),"quality":"low"|"medium"|"high"|"very_low"? (Ideogram),"background":"opaque"|"transparent"|"auto"? (Seedream 5.5 on BytePlus and Nano Banana 3: transparent returns a PNG with alpha),"width":1..30000?,"height":1..30000?,"fit":"grow"|"exact"? (selection mode, the panel's Grow canvas to fit: enlarge the whole canvas when the result has more pixels than the area, or resample the result into it; a smaller result is always enlarged to fill the area),"thinking":"minimal"|"medium"|"high"? (Google),"search":"off"|"web"|"web_image"? (Google Search grounding),"png":bool? (Google lossless output),"hardMask":bool? (Nano Banana 3, selection mode: only the selected pixels may change; the surroundings are sent for context),"output":"image"|"animation"|"svg"? (Google: animation draws a flipbook sheet cut into frame layers and opens the Animation Preview; svg is Nano Banana 3's layered SVG, opened as editable shape layers),"frames":4|9|16? (animation),"videoUrl":string? (Google: a public YouTube link to use as input),"keep":bool? (Google keeps the request for follow-up edits),"continue":bool? (continue the last kept Google result),"guide":layer id|null? (selection mode, any model but Ideogram, image output: a layer of marks showing where the edit goes, kept until changed; the picture is captured without it, a second capture with the marks goes as the image after the picture (and the hard mask), and the prompt tells the model the marks only show where to edit; the layer must be visible and takes one of the 13 reference places)} Uses current prompt/options and additional reference images from the panel when omitted. Google models run at Google AI Studio with a Google key (up to 14 input images); Seedream 5.5 runs on BytePlus ModelArk (with only a Replicate key it falls back to Seedream 5.0 Pro, which Replicate hosts); the rest at Replicate. Seedream prompts <=4000 characters; others <=64KiB. Selected-area mode captures visible merged pixels (areas up to 100 MP; big areas send a reduced reference), original geometry and exact coverage before starting, then adds a separate layer there. Canvas mode uses only the prompt/additional references and opens an independent canvas at width/height (<=100000000 pixels). Ideogram requires selection mode and sends the selection's black-edit/white-preserve mask. Provider key must already be configured; requests bill that API account. Returns immediately; poll ui.inspect.yorusAi.busy and ui.inspect.yorusAiSettings.status and use yorusai.cancel to stop."#;
    let upscale = r#"{"engine":"crystal"|"nano-banana-3"?,"scaleFactor":2..8? (Crystal),"size":"2K"|"4K"|"8K"? (Nano Banana 3; 8K from a small area goes through 2K first, two billed pictures),"mode":"selection"|"canvas"?} Crystal Upscale via Replicate, or Nano Banana 3's upscaler via Google AI Studio. Requires a nonempty selection and that provider's saved key. Captures the original visible merged rectangle and selection coverage. Selection mode adds a separate layer at the same position/size (growing the canvas when Grow canvas to fit is on); explicit canvas mode opens a fresh canvas at the upscaled size. Output must fit an 8K picture (67108864 pixels). Returns immediately; poll ui.inspect.yorusAi.busy and ui.inspect.yorusAiSettings.status. Provider bills the configured API account."#;
    let layers = r#"{"engine":"seedream"|"nano-banana-3"?,"prompt":string? (optional instructions, <=4000 characters for Seedream),"resolution":string? (Seedream:1K|1.5K|2K; Nano Banana 3:1K|2K|4K),"maxLayers":2..100? (Seedream: images returned at most, base included; each is billed),"textLayers":bool? (Seedream: read text layers' text and name them by it),"layers":2..8? (Nano Banana 3: layers, background included),"names":string? (Nano Banana 3: what each layer after the background holds, one per line)} Layer Separation with Seedream 5.5 via BytePlus ModelArk, or Nano Banana 3 via Google AI Studio (an inpainted background plus full-canvas transparent layers). Requires an open image and that provider's key. Uses the selected area and original selection coverage when present, otherwise the whole visible canvas. Adds separate layers inside that saved original frame in z-order. Does not change source layers or a newer selection; closed/resized source retains results for explicit recovery. Returns immediately; poll ui.inspect.yorusAi.busy and ui.inspect.yorusAiSettings.status. Provider bills the configured API account."#;
    let extract = r#"{"kind":"objects"|"depth"|"normals"|"segmentation"?,"objects":string? (objects to cut out or segment, one per line, at most 10; each cutout is one billed picture),"centered":bool? (cutouts centred on their own new canvases instead of in place),"grayDepth":bool? (also a grayscale depth layer, near light and far dark),"resolution":"1K"|"2K"|"4K"?} Nano Banana 3 via Google AI Studio: transparent object cutouts, a metric rainbow depth map, camera-space surface normals or instance segmentation, added as layers registered to the selected area, or to the visible canvas without a selection. Requires a Google key. Returns immediately; poll ui.inspect.yorusAi.busy and ui.inspect.yorusAiSettings.status."#;
    let run = format!(
        "{{\"operation\":\"remix\"|\"upscale\"|\"layers\"|\"extract\"?, ...operation parameters}} Defaults to the visible YorusAi workflow. Remix: {remix} Upscale: {upscale} Layers: {layers} Extract: {extract}"
    );
    let current = if ["remix", "upscale", "layers", "extract"].contains(&app.ui.yorus_ai.tab.as_str()) { app.ui.yorus_ai.tab.as_str() } else { "remix" };
    [
        ("yorusai.run", "Run YorusAi operation", Some(current), run),
        ("yorusai.remix", "Generate YorusAi remix", Some("remix"), remix.into()),
        ("yorusai.upscale", "Upscale with YorusAi", Some("upscale"), upscale.into()),
        ("yorusai.layers", "Separate layers with YorusAi", Some("layers"), layers.into()),
        ("yorusai.extract", "Extract with Nano Banana 3", Some("extract"), extract.into()),
        ("yorusai.inspect", "Inspect YorusAi settings", None, "{} -> {settings,runtime:{busy,keys:{replicate,byteplus,google},keysLoaded,referenceCount,retainedResults,canContinue,notes,guide}}. Only key presence is returned; key values and image bytes are never exposed.".into()),
        ("yorusai.cancel", "Stop YorusAi operation", None, "{} -> {stopping:bool}. Requests cancellation of the current Direct provider operation; late image results are not placed. Idempotent when idle.".into()),
    ].into_iter().map(|(id, label, operation, params)| {
        let reason = operation.and_then(|operation| disabled_reason(app, operation));
        let needs_document = app.session.active().is_none() && reason.as_deref().is_some_and(|r| r.starts_with("no document"));
        json!({"id":id,"label":label,"menu":[],"shortcut":null,"params":params,"enabled":reason.is_none(),"disabledReason":reason,"needsDocument":needs_document})
    }).collect()
}

fn status(app: &mut PhotocraftApp, message: impl Into<String>, error: bool) {
    app.ui.yorus_ai.status = message.into();
    app.ui.yorus_ai.error = error;
}

/// Whether `model` runs at Google AI Studio.
fn is_google(model: &str) -> bool {
    model == NB3 || model.starts_with("google-")
}

fn provider(model: &str, keys: DirectKeys) -> &'static str {
    match model {
        // Seedream 5.5 is on BytePlus ModelArk only; Replicate still hosts Seedream 5.0 Pro.
        "seedream-5.5" if keys.byteplus || !keys.replicate => "byteplus",
        model if is_google(model) => "google",
        _ => "replicate",
    }
}

/// The provider an operation runs at with the panel's choices.
fn route(s: &State, operation: &str, keys: DirectKeys) -> &'static str {
    match operation {
        "upscale" if s.upscale_engine == NB3 => "google",
        "upscale" => "replicate",
        "layers" if s.layer_engine == NB3 => "google",
        "layers" => "byteplus",
        "extract" => "google",
        _ => provider(&s.model, keys),
    }
}

/// A remix that needs no capture: a new canvas, or Nano Banana 3's layered SVG.
fn fresh_canvas(s: &State) -> bool {
    s.new_canvas || (s.model == NB3 && s.google_output == "svg")
}

fn has_key(keys: DirectKeys, name: &str) -> bool {
    match name {
        "replicate" => keys.replicate,
        "byteplus" => keys.byteplus,
        "google" => keys.google,
        _ => false,
    }
}

fn provider_name(name: &str) -> &'static str {
    match name {
        "replicate" => "Replicate",
        "byteplus" => "BytePlus ModelArk",
        "google" => "Google AI Studio",
        _ => "Provider",
    }
}

fn resolutions(model: &str) -> &'static [&'static str] {
    match model {
        "flux-3" => &["768sq", "1k", "1.5k", "2k", "4k"],
        "seedream-5.5" => &["1K", "1.5K", "2K"],
        NB3 => &["1K", "2K", "4K", "8K"],
        _ => &["1K", "2K", "4K"],
    }
}

fn ratios(model: &str) -> Vec<&'static str> {
    if is_google(model) {
        return GOOGLE_RATIOS.iter().copied().filter(|r| model != "google-nano-banana-pro" || !matches!(*r, "4:1" | "1:4" | "8:1" | "1:8")).collect();
    }
    // Seedream takes any ratio as explicit pixels on BytePlus, but its Replicate fallback lists
    // fixed ratios without 5:4 and 4:5.
    RATIOS.iter().copied().filter(|r| model != "seedream-5.5" || !matches!(*r, "5:4" | "4:5")).collect()
}

/// Nano Banana 3's price for `count` pictures at `size`, as a hint.
fn nb3_price(size: &str, count: usize) -> String {
    let each = NB3_PRICES.iter().find(|(tier, _)| *tier == size).or(NB3_PRICES.first()).map_or(0.0, |(_, price)| *price);
    format!("≈ ${:.2}", each * count as f64)
}

fn normalize(s: &mut State) {
    if let Some((_, replacement)) = RETIRED_MODELS.iter().find(|(old, _)| *old == s.model) {
        s.model = (*replacement).into();
    }
    if !MODELS.iter().any(|(model, _)| *model == s.model) {
        s.model = "nano-banana-2.1".into();
    }
    if !["remix", "upscale", "layers", "extract"].contains(&s.tab.as_str()) {
        s.tab = "remix".into();
    }
    if !["minimal", "medium", "high"].contains(&s.google_thinking.as_str()) {
        s.google_thinking = "medium".into();
    }
    if !["off", "web", "web_image"].contains(&s.google_search.as_str()) {
        s.google_search = "off".into();
    }
    if !["image", "animation", "svg"].contains(&s.google_output.as_str()) || (s.google_output == "svg" && s.model != NB3) {
        s.google_output = "image".into();
    }
    if ![4, 9, 16].contains(&s.animation_frames) {
        s.animation_frames = 9;
    }
    if s.video_url.len() > 512 {
        s.video_url.clear();
    }
    if !["crystal", NB3].contains(&s.upscale_engine.as_str()) {
        s.upscale_engine = "crystal".into();
    }
    if !["2K", "4K", "8K"].contains(&s.upscale_size.as_str()) {
        s.upscale_size = "4K".into();
    }
    if !["seedream", NB3].contains(&s.layer_engine.as_str()) {
        s.layer_engine = "seedream".into();
    }
    s.layer_count = s.layer_count.clamp(2, 8);
    if !["objects", "depth", "normals", "segmentation"].contains(&s.extract_kind.as_str()) {
        s.extract_kind = "objects".into();
    }
    if !["1K", "2K", "4K"].contains(&s.tool_resolution.as_str()) {
        s.tool_resolution = "2K".into();
    }
    if !resolutions(&s.model).contains(&s.resolution.as_str()) {
        let changed_case = if s.model == "flux-3" { s.resolution.to_lowercase() } else { s.resolution.to_uppercase() };
        s.resolution =
            if resolutions(&s.model).contains(&changed_case.as_str()) { changed_case } else { resolutions(&s.model).first().copied().unwrap_or("1K").into() };
    }
    if !ratios(&s.model).contains(&s.ratio.as_str()) {
        s.ratio = "auto".into();
    }
    if !["low", "medium", "high"].contains(&s.quality.as_str()) {
        s.quality = "high".into();
    }
    if !["very_low", "low", "medium", "high"].contains(&s.ideogram_quality.as_str()) {
        s.ideogram_quality = "medium".into();
    }
    if !["1K", "1.5K", "2K"].contains(&s.layer_resolution.as_str()) {
        s.layer_resolution = "1K".into();
    }
    if !BACKGROUNDS.contains(&s.background.as_str()) {
        s.background = "opaque".into();
    }
    s.layer_max = s.layer_max.clamp(2, MAX_LAYER_IMAGES);
    s.scale_factor = s.scale_factor.clamp(2, 8);
    if s.model == "ideogram-4-5-precise-edit" {
        s.new_canvas = false;
    }
}

/// An area or canvas the engine places into: up to 100 MP and 30,000 pixels per side. (A big
/// selection sends a reduced reference; the result still fills it.)
fn check_size([width, height]: [u32; 2]) -> Result<(), String> {
    use photocraft_engine::generative_cmds::{MAX_AREA_PIXELS, MAX_AREA_SIDE};
    if width == 0 || height == 0 || width > MAX_AREA_SIDE || height > MAX_AREA_SIDE || u64::from(width) * u64::from(height) > MAX_AREA_PIXELS {
        return Err("The image must fit within 100,000,000 pixels and 30,000 pixels per side.".into());
    }
    Ok(())
}

/// A Google animation's flipbook sheet: columns, rows and frames.
fn sheet(s: &State, operation: &str) -> Option<[u32; 3]> {
    let columns = match s.animation_frames {
        4 => 2,
        16 => 4,
        _ => 3,
    };
    (operation == "remix" && is_google(&s.model) && s.google_output == "animation").then_some([columns, columns, s.animation_frames])
}

/// Whether a remix with these choices can send guide marks: a selected-area edit drawn as one
/// picture by a model that reads its input images in order (Ideogram's are style references).
fn guide_possible(s: &State) -> bool {
    !s.new_canvas && s.model != "ideogram-4-5-precise-edit" && (!is_google(&s.model) || s.google_output == "image")
}

/// The layer of guide marks a remix of the active document sends: the one chosen for this
/// document, while it exists and the panel's choices can use it.
fn guide_layer(app: &PhotocraftApp) -> Option<photocraft_doc::LayerId> {
    let (document, layer) = app.yorus_ai_runtime.guide?;
    let active = app.session.active()?;
    let id = photocraft_doc::LayerId(layer);
    (active.doc.id.0 == document && active.doc.layer(id).is_some() && guide_possible(&app.ui.yorus_ai)).then_some(id)
}

/// The guide's place among the images a model reads: after the picture, and after the mask of
/// Nano Banana 3's hard-mask edit. The panel's other references follow it.
fn guide_position(s: &State) -> usize {
    if s.model == NB3 && s.google_mask { 3 } else { 2 }
}

/// The prompt of a guided edit: image 1 is the picture to edit and image `position` the same
/// picture with the user's marks over it, which show where `prompt` applies.
fn guided_prompt(prompt: &str, position: usize) -> String {
    format!(
        "Image 1 is the picture to edit. Image {position} is the same picture with the user's guide marks drawn over it. \
         The marks only show where the edit goes and are not part of the picture.\n\
         Make this edit to image 1 at each marked place, following each mark's position, size and direction and the \
         picture's perspective, scale and lighting: {}\n\
         Return image 1 with the edit made. Leave no trace of the marks and keep everything else as it is.",
        prompt.trim()
    )
}

/// The document's layers top to bottom, as the Layers panel lists them, nested ones indented.
fn layer_choices(layers: &[photocraft_doc::Layer], depth: usize, out: &mut Vec<(Option<u64>, String)>) {
    for layer in layers.iter().rev() {
        out.push((Some(layer.id.0), format!("{}{}", "    ".repeat(depth), layer.name)));
        if let Some(children) = layer.children().filter(|_| depth < 32) {
            layer_choices(children, depth + 1, out);
        }
    }
}

/// Remix's guide marks: the layer of marks that show where the edit goes. The model gets the
/// picture without that layer and a copy with it, so the marks never become part of the result.
fn guide_ui(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    if !guide_possible(&app.ui.yorus_ai) {
        return;
    }
    let Some(active) = app.session.active() else { return };
    let document = active.doc.id.0;
    let mut choices = vec![(None, "None".to_owned())];
    layer_choices(&active.doc.layers, 0, &mut choices);
    let options: Vec<(Option<u64>, &str)> = choices.iter().map(|(id, name)| (*id, name.as_str())).collect();
    let mut chosen = guide_layer(app).map(|id| id.0);
    ui.label("Guide marks");
    let width = ui.available_width();
    let changed = ui
        .scope(|ui| {
            // A long layer name is cut short instead of widening the panel.
            ui.style_mut().wrap_mode = Some(egui::TextWrapMode::Truncate);
            crate::widgets::dropdown_literal(ui, "yorus-guide", "Guide marks", &mut chosen, &options, width)
        })
        .inner;
    if changed {
        app.yorus_ai_runtime.guide = chosen.map(|layer| (document, layer));
    }
    ui.small(if chosen.is_some() {
        "The model gets the selection without this layer, plus a copy with your marks showing where the edit goes."
    } else {
        "Drew where things should go? Choose the layer with your marks."
    });
}

fn capture(app: &mut PhotocraftApp, operation: &str, guide: Option<photocraft_doc::LayerId>) -> Result<CapturedInput, String> {
    let s = &app.ui.yorus_ai;
    let grid = sheet(s, operation);
    if operation == "remix" && fresh_canvas(s) {
        let size = [s.width, s.height];
        check_size(size)?;
        return Ok(CapturedInput {
            reference: None,
            mask: None,
            input_size: size,
            guide: None,
            placement: Placement { target: None, size: Some(size), operation: operation.into(), grid },
        });
    }
    let active = app.session.active().ok_or("Open an image first.")?;
    if !["layers", "extract"].contains(&operation) && active.doc.selection.is_none() {
        return Err("Select a nonempty area first.".into());
    }
    let ideogram = operation == "remix" && s.model == "ideogram-4-5-precise-edit";
    let hard_mask = operation == "remix" && s.model == NB3 && s.google_mask && s.google_output == "image";
    // A hard mask keeps the edit to the selection, so the model may see its surroundings.
    let area = if hard_mask { json!({"margin": MASK_MARGIN}) } else { json!({}) };
    // With guide marks the picture goes without their layer, and a second capture shows them.
    let mut params = area.clone();
    if let Some(layer) = guide {
        params["hide"] = json!([layer.0]);
    }
    let value = app.run("ai.capture", params)?;
    let target = value.get("target").cloned().ok_or("Image capture returned no destination.")?;
    let number = |key: &str| value.get(key).and_then(Value::as_u64).and_then(|n| u32::try_from(n).ok());
    let width = number("width").ok_or("Image capture returned no width.")?;
    let height = number("height").ok_or("Image capture returned no height.")?;
    // A big area sends a reduced reference; the result still fills the whole area.
    let input_size = [number("referenceWidth").unwrap_or(width), number("referenceHeight").unwrap_or(height)];
    let reference =
        STANDARD.decode(value.get("reference").and_then(Value::as_str).ok_or("Image capture returned no reference.")?).map_err(|e| e.to_string())?;
    let mask = if ideogram || hard_mask { selection_mask(&target, [width, height], input_size, ideogram)? } else { None };
    let guide = match guide {
        Some(_) => {
            let marked = app.run("ai.capture", area)?;
            Some(STANDARD.decode(marked.get("reference").and_then(Value::as_str).ok_or("Image capture returned no guide.")?).map_err(|e| e.to_string())?)
        }
        None => None,
    };
    let s = &app.ui.yorus_ai;
    let new_upscale = operation == "upscale" && s.upscale_new_canvas;
    let size = match (new_upscale, s.upscale_engine == NB3) {
        // Nano Banana 3's upscale opens at the size it returns.
        (true, true) => None,
        (true, false) => {
            let factor = s.scale_factor;
            Some([
                input_size[0].checked_mul(factor).ok_or("Upscale width is too large.")?,
                input_size[1].checked_mul(factor).ok_or("Upscale height is too large.")?,
            ])
        }
        (false, _) => Some([width, height]),
    };
    if let Some(size) = size {
        check_size(size)?;
    }
    Ok(CapturedInput {
        reference: Some(reference),
        mask,
        input_size,
        guide,
        placement: Placement { target: (!new_upscale).then_some(target), size, operation: operation.into(), grid },
    })
}

fn decode_image(bytes: &[u8]) -> Result<Image, String> {
    if bytes.len() > MAX_REFERENCE_BYTES {
        return Err("Reference image exceeds 64 MiB.".into());
    }
    let format = photocraft_codecs::detect(bytes).ok_or("Use a PNG, JPEG or WebP reference image.")?;
    if !matches!(format, Format::Png | Format::Jpeg | Format::WebP) {
        return Err("Use a PNG, JPEG or WebP reference image.".into());
    }
    photocraft_codecs::decode_with(
        bytes,
        &DecodeOptions { limits: Limits { max_width: 16_384, max_height: 16_384, max_pixels: 16_777_216, max_alloc: 128 << 20 }, ..Default::default() },
    )
    .map_err(|e| e.to_string())
}

/// The captured selection as an edit mask at the reference's `size` (the coverage is at the
/// captured `area`'s). Ideogram: black where it may edit, white where it keeps, and `None` for a
/// whole rectangle. Nano Banana 3's hard mask: white where it may edit.
fn selection_mask(target: &Value, area: [u32; 2], size: [u32; 2], ideogram: bool) -> Result<Option<Vec<u8>>, String> {
    use photocraft_engine::generative_cmds::{MAX_AREA_PIXELS, MAX_AREA_SIDE};
    let coverage = match target.get("coverage").and_then(Value::as_str) {
        Some(data) => {
            let bytes = STANDARD.decode(data).map_err(|e| e.to_string())?;
            let limits = Limits { max_width: MAX_AREA_SIDE, max_height: MAX_AREA_SIDE, max_pixels: MAX_AREA_PIXELS, max_alloc: 256 << 20 };
            let image = photocraft_codecs::decode_with(&bytes, &DecodeOptions { limits, ..Default::default() }).map_err(|e| e.to_string())?;
            if image.layout() != ChannelLayout::Gray || image.dimensions() != (area[0], area[1]) {
                return Err("Captured selection mask has invalid dimensions.".into());
            }
            Some(image)
        }
        None if ideogram => return Ok(None),
        // The whole rectangle may change.
        None => None,
    };
    let [width, height] = size;
    if width == 0 || height == 0 || area.contains(&0) {
        return Err("Captured selection mask has invalid dimensions.".into());
    }
    let mut values = Vec::with_capacity(width as usize * height as usize);
    let (mut any, mut all) = (false, true);
    for y in 0..height {
        // The coverage pixel at the centre of each mask pixel.
        let sy = ((u64::from(y) * 2 + 1) * u64::from(area[1]) / (u64::from(height) * 2)).min(u64::from(area[1] - 1)) as u32;
        for x in 0..width {
            let sx = ((u64::from(x) * 2 + 1) * u64::from(area[0]) / (u64::from(width) * 2)).min(u64::from(area[0] - 1)) as u32;
            let selected = coverage.as_ref().is_none_or(|image| image.get(sx, sy, 0) >= 0.5);
            (any, all) = (any || selected, all && selected);
            values.push(if selected != ideogram { 1.0 } else { 0.0 });
        }
    }
    if ideogram && all {
        return Ok(None);
    }
    if !any {
        return Err("The selection is too thin to mark at the reference's size; select a larger area.".into());
    }
    let image = Image::from_normalized(width, height, ChannelLayout::Gray, SampleType::U8, &values).map_err(|e| e.to_string())?;
    photocraft_codecs::encode(&image, Format::Png, &EncodeOptions { embed_metadata: false, ..Default::default() }).map(Some).map_err(|e| e.to_string())
}

fn start(app: &mut PhotocraftApp, operation: &str) -> Result<Value, String> {
    if app.yorus_ai_runtime.busy() || app.codex_runtime.busy() {
        return Err("Wait for the current AI operation to finish, or stop it first.".into());
    }
    if !app.yorus_ai_runtime.pending.is_empty() {
        return Err("Place or discard the retained results first.".into());
    }
    if app.services.yorus_ai_generate.is_none() {
        return Err("YorusAi Direct is available in the native desktop build.".into());
    }
    normalize(&mut app.ui.yorus_ai);
    let s = &app.ui.yorus_ai;
    let model: String = match operation {
        "remix" => s.model.clone(),
        "upscale" if s.upscale_engine == NB3 => NB3.into(),
        "upscale" => "crystal-upscaler".into(),
        "layers" if s.layer_engine == NB3 => NB3.into(),
        "layers" => "seedream-5.5".into(),
        "extract" => NB3.into(),
        _ => return Err("Unknown YorusAi operation.".into()),
    };
    let route = route(s, operation, app.yorus_ai_runtime.keys);
    if !has_key(app.yorus_ai_runtime.keys, route) {
        return Err(format!("Add your {} API key first.", provider_name(route)));
    }
    let prompt = match operation {
        "layers" => s.layer_prompt.clone(),
        "remix" => s.prompt.clone(),
        _ => String::new(),
    };
    if operation == "remix" && prompt.trim().is_empty() {
        return Err("Enter a prompt first.".into());
    }
    let guide = if operation == "remix" { guide_layer(app) } else { None };
    if let Some(layer) = guide {
        if app.session.active().and_then(|active| active.doc.layer(layer)).is_some_and(|layer| !layer.visible) {
            return Err("Show the guide marks layer first: hidden marks can't guide the edit.".into());
        }
        if app.yorus_ai_runtime.references.len() >= MAX_REFS {
            return Err(format!("The guide marks take one of the {MAX_REFS} reference places; remove a reference image first."));
        }
    }
    let prompt = if guide.is_some() { guided_prompt(&prompt, guide_position(s)) } else { prompt };
    if prompt.len() > 64 << 10 || ((model == "seedream-5.5") && prompt.chars().count() > 4000) {
        return Err("This model accepts prompts up to 4,000 characters (64 KiB maximum).".into());
    }
    let captured = capture(app, operation, guide)?;
    let request = request_for(app, operation, model, prompt, &captured);
    // A new result replaces the model's notes about the last one.
    app.yorus_ai_runtime.notes.clear();
    launch(app, request, captured.placement, route)
}

/// The Direct request for the panel's choices and a capture.
fn request_for(app: &PhotocraftApp, operation: &str, model: String, prompt: String, captured: &CapturedInput) -> DirectRequest {
    let s = &app.ui.yorus_ai;
    let google_layers = operation == "layers" && s.layer_engine == NB3;
    // Only Nano Banana 3 (and Seedream) draw transparency; the other Google models choose.
    let background = if is_google(&model) && model != NB3 { "auto".into() } else { s.background.clone() };
    DirectRequest {
        operation: operation.into(),
        prompt,
        ratio: s.ratio.clone(),
        resolution: match operation {
            "layers" if google_layers => s.tool_resolution.clone(),
            "layers" => s.layer_resolution.clone(),
            "extract" => s.tool_resolution.clone(),
            _ => s.resolution.clone(),
        },
        quality: if s.model == "ideogram-4-5-precise-edit" { s.ideogram_quality.clone() } else { s.quality.clone() },
        scale_factor: s.scale_factor,
        reference: captured.reference.clone(),
        mask: captured.mask.clone(),
        // The guide marks go first, so a model reads them right after the picture.
        references: if operation == "remix" {
            captured.guide.iter().cloned().chain(app.yorus_ai_runtime.references.iter().map(|r| r.bytes.clone())).collect()
        } else {
            Vec::new()
        },
        input_size: captured.input_size,
        background,
        max_layers: s.layer_max,
        text_layers: s.layer_text,
        google: google_options(s, operation, &app.yorus_ai_runtime.last_interaction),
        model,
        cancel: Arc::new(AtomicBool::new(false)),
    }
}

fn google_options(s: &State, operation: &str, last_interaction: &str) -> GoogleOptions {
    let remix = operation == "remix";
    let svg = remix && s.model == NB3 && s.google_output == "svg";
    GoogleOptions {
        thinking: s.google_thinking.clone(),
        search: if remix { s.google_search.clone() } else { "off".into() },
        png: s.google_png,
        hard_mask: remix && s.model == NB3 && s.google_mask && !s.new_canvas && s.google_output == "image",
        // Only a remix can be continued, so nothing else is kept at Google.
        keep_history: remix && s.google_keep,
        previous_interaction: if remix && s.google_keep && s.google_continue && !svg { last_interaction.into() } else { String::new() },
        video_url: if remix { s.video_url.trim().into() } else { String::new() },
        animation_frames: sheet(s, operation).map_or(0, |[_, _, frames]| frames),
        svg,
        upscale_size: s.upscale_size.clone(),
        layer_count: s.layer_count,
        layer_names: s.layer_names.clone(),
        extract: s.extract_kind.clone(),
        objects: s.extract_objects.clone(),
        centered: s.extract_centered,
        gray_depth: s.depth_gray,
    }
}

/// Hand `request` to the provider service; its results go to `placement`.
fn launch(app: &mut PhotocraftApp, request: DirectRequest, placement: Placement, route: &str) -> Result<Value, String> {
    let generate = app.services.yorus_ai_generate.as_ref().ok_or("YorusAi Direct is available in the native desktop build.")?;
    let operation = request.operation.clone();
    let cancel = request.cancel.clone();
    let (tx, rx) = mpsc::channel();
    generate(request, tx);
    app.yorus_ai_runtime.events = Some(rx);
    app.yorus_ai_runtime.cancel = Some(cancel);
    app.yorus_ai_runtime.placement = Some(placement);
    status(app, format!("Sending to {}…", provider_name(route)), false);
    Ok(json!({"started":true,"operation":operation}))
}

/// One 1K Nano Banana 3 picture from a fixed prompt, opened in a new canvas at its own size:
/// shows the saved Google key can generate. Billed as one 1K picture.
fn test_image(app: &mut PhotocraftApp) -> Result<Value, String> {
    if app.yorus_ai_runtime.busy() || app.codex_runtime.busy() {
        return Err("Wait for the current AI operation to finish, or stop it first.".into());
    }
    if !app.yorus_ai_runtime.pending.is_empty() {
        return Err("Place or discard the retained results first.".into());
    }
    if !app.yorus_ai_runtime.keys.google {
        return Err("Save your Google AI Studio API key first.".into());
    }
    let request = DirectRequest {
        operation: "remix".into(),
        model: NB3.into(),
        prompt: TEST_PROMPT.into(),
        ratio: "1:1".into(),
        resolution: "1K".into(),
        quality: "high".into(),
        scale_factor: 2,
        reference: None,
        mask: None,
        references: Vec::new(),
        input_size: [1024, 1024],
        background: "auto".into(),
        max_layers: 2,
        text_layers: false,
        google: GoogleOptions { thinking: "minimal".into(), search: "off".into(), ..Default::default() },
        cancel: Arc::new(AtomicBool::new(false)),
    };
    // Its own operation: a test picture neither continues nor ends a kept remix.
    launch(app, request, Placement { target: None, size: None, operation: "test".into(), grid: None }, "google")
}

fn apply(app: &mut PhotocraftApp, image: &DirectImage) -> Result<Value, String> {
    let placement = app.yorus_ai_runtime.placement.as_ref().ok_or("No saved image destination.")?;
    let name: String = if image.name.trim().is_empty() { "YorusAi result".into() } else { image.name.chars().take(64).collect() };
    // A layered SVG opens as its own document of editable shape layers and text.
    if photocraft_io::svg::is_svg(&image.bytes) {
        let warnings = app.open_bytes(&format!("{name}.svg"), &image.bytes)?;
        return Ok(json!({"svg":true,"warnings":warnings.len()}));
    }
    let data = STANDARD.encode(&image.bytes);
    let grid = placement.grid.map(|[columns, rows, count]| json!({"columns":columns,"rows":rows,"count":count}));
    let (command, mut params, document) = match &placement.target {
        Some(target) if !image.separate => {
            let fit = if app.ui.yorus_ai.grow_document { "grow" } else { "exact" };
            ("ai.apply", json!({"target":target,"data":data,"name":name,"fit":fit}), target.get("document").and_then(Value::as_u64))
        }
        _ => {
            let mut params = json!({"data":data,"name":name});
            // A separate result (a centred cutout) opens at its own size.
            if let (Some([width, height]), false) = (placement.size, image.separate) {
                params["width"] = json!(width);
                params["height"] = json!(height);
            }
            ("ai.open", params, None)
        }
    };
    if let Some(grid) = grid {
        params["grid"] = grid;
    }
    let previous = app.session.active_index();
    if let Some(document) = document {
        let index = app.session.documents().iter().position(|d| d.doc.id.0 == document).ok_or("The original canvas was closed; the results are retained.")?;
        if !app.session.set_active(index) {
            return Err("Could not activate the original canvas.".into());
        }
    }
    let result = app.session.execute(command, params).map_err(|e| e.to_string());
    if document.is_some()
        && let Some(index) = previous
    {
        app.session.set_active(index);
    }
    app.sync_views();
    // Only a placement in the original canvas moves its anchor: a result opened as its own
    // document (a centred cutout) leaves the rest of the request's destination as it was.
    if command == "ai.apply"
        && let Ok(value) = &result
        && let Some(placement) = app.yorus_ai_runtime.placement.as_mut()
        && let Some(target) = placement.target.as_mut()
    {
        // A grown document has a new size: the rest of this request uses the new target.
        if let Some(grown) = value.get("target") {
            *target = grown.clone();
        }
        if let Some(layer) = value.get("layers").and_then(Value::as_array).and_then(|layers| layers.last()).or_else(|| value.get("layer")) {
            target["anchorLayer"] = layer.clone();
        }
    }
    result
}

fn place_pending(app: &mut PhotocraftApp) {
    let mut count = 0;
    let mut notes = Vec::new();
    let mut animation = None;
    while let Some(image) = app.yorus_ai_runtime.pending.pop_front() {
        match apply(app, &image) {
            Err(error) => {
                app.yorus_ai_runtime.pending.push_front(image);
                status(app, format!("Results are ready. {error}"), true);
                return;
            }
            Ok(value) => {
                count += 1;
                notes.extend(placement_note(&value));
                if value.get("frames").and_then(Value::as_u64).unwrap_or(1) > 1 {
                    animation = Some(value);
                }
            }
        }
    }
    let operation = app.yorus_ai_runtime.placement.as_ref().map(|p| p.operation.as_str()).unwrap_or("remix");
    let mut message = match (operation, &animation) {
        (_, Some(value)) => format!("Animation added as {} frame layers; the first is shown.", value.get("frames").and_then(Value::as_u64).unwrap_or(0)),
        ("layers", None) => format!("Added {count} positioned, separate layers."),
        ("extract", None) => format!("Added {count} extracted result(s)."),
        _ => "Image ready in its saved destination.".into(),
    };
    notes.dedup();
    for note in notes {
        message.push(' ');
        message.push_str(&note);
    }
    status(app, message, false);
    // An animation plays in the Animation Preview, beside the frame layers it makes.
    if let Some(value) = animation {
        let target = app.yorus_ai_runtime.placement.as_ref().and_then(|p| p.target.as_ref()).and_then(|t| t.get("document")).and_then(Value::as_u64);
        crate::animation_preview::open_result(app, &value, target);
    }
}

/// What the placement did beyond adding the layer: a grown canvas, or a growth it had to skip.
fn placement_note(value: &Value) -> Option<String> {
    if let Some(grown) = value.get("grown") {
        let size = |key: &str| grown.get(key).and_then(Value::as_u64).unwrap_or(0);
        return Some(format!("The canvas grew to {} × {} px to keep every generated pixel.", size("width"), size("height")));
    }
    value.get("growSkipped").and_then(Value::as_str).map(|reason| {
        let reason: String = reason.chars().take(160).collect();
        format!("The canvas could not grow ({reason}), so the result was fitted into the selection.")
    })
}

pub fn poll(app: &mut PhotocraftApp, ctx: &egui::Context) {
    if !app.yorus_ai_runtime.keys_loaded && app.yorus_ai_runtime.key_reply.is_none() {
        refresh_keys(app);
    }
    match app.yorus_ai_runtime.key_reply.as_ref().map(Receiver::try_recv) {
        Some(Ok(result)) => {
            app.yorus_ai_runtime.key_reply = None;
            app.yorus_ai_runtime.keys_loaded = true;
            match result {
                Ok(keys) => {
                    app.yorus_ai_runtime.keys = keys;
                    if app.ui.yorus_ai.status == "Saving provider key…" || app.ui.yorus_ai.status == "Removing provider key…" {
                        status(app, "Provider keys updated.", false);
                    }
                }
                Err(error) => status(app, error, true),
            }
        }
        Some(Err(TryRecvError::Disconnected)) => {
            app.yorus_ai_runtime.key_reply = None;
            app.yorus_ai_runtime.keys_loaded = true;
            status(app, "The provider key service closed its connection.", true);
        }
        _ => {}
    }
    poll_key_test(app);
    loop {
        match app.yorus_ai_runtime.events.as_ref().map(Receiver::try_recv) {
            Some(Ok(DirectEvent::Status(message))) => status(app, message, false),
            Some(Ok(DirectEvent::Interaction { id, text })) => {
                // Only a remix can be continued; a kept one replaces the last, an unkept one
                // ends the chain.
                if app.yorus_ai_runtime.placement.as_ref().is_some_and(|p| p.operation == "remix") {
                    app.yorus_ai_runtime.last_interaction = id;
                }
                app.yorus_ai_runtime.notes = text;
            }
            Some(Ok(DirectEvent::Completed(mut images))) => {
                app.yorus_ai_runtime.events = None;
                if app.yorus_ai_runtime.cancel.as_ref().is_some_and(|c| c.load(Ordering::Relaxed)) {
                    status(app, "Cancelled.", false);
                    break;
                }
                if images.is_empty() {
                    status(app, "The provider returned no images.", true);
                    break;
                }
                images.sort_by_key(|image| image.z_index);
                app.yorus_ai_runtime.pending.extend(images);
                place_pending(app);
                break;
            }
            Some(Ok(DirectEvent::Error(error))) => {
                app.yorus_ai_runtime.events = None;
                status(app, error, true);
                break;
            }
            Some(Err(TryRecvError::Disconnected)) => {
                app.yorus_ai_runtime.events = None;
                status(app, "The provider connection closed before a result arrived.", true);
                break;
            }
            _ => break,
        }
    }
    if app.yorus_ai_runtime.busy() || app.yorus_ai_runtime.key_reply.is_some() || app.yorus_ai_runtime.key_test.is_some() {
        ctx.request_repaint_after(std::time::Duration::from_millis(80));
    }
}

/// The answer of a running key test, kept beside the key controls (never in the saved status).
fn poll_key_test(app: &mut PhotocraftApp) {
    let answer = match app.yorus_ai_runtime.key_test.as_ref().map(Receiver::try_recv) {
        Some(Ok(Ok(message))) => (message, false),
        Some(Ok(Err(error))) => (error, true),
        Some(Err(TryRecvError::Disconnected)) => ("The key test stopped before it answered.".into(), true),
        _ => return,
    };
    app.yorus_ai_runtime.key_test = None;
    app.yorus_ai_runtime.key_message = Some(answer);
}

fn test_key(app: &mut PhotocraftApp) -> Result<(), String> {
    if app.yorus_ai_runtime.key_test.is_some() {
        return Err("Wait for the key test to finish.".into());
    }
    let provider = app.yorus_ai_runtime.key_provider.clone();
    if !["replicate", "byteplus", "google"].contains(&provider.as_str()) {
        return Err("Choose a provider first.".into());
    }
    if !has_key(app.yorus_ai_runtime.keys, &provider) {
        return Err(format!("Save a {} key first.", provider_name(&provider)));
    }
    let test = app.services.yorus_ai_test_key.as_ref().ok_or("The native credential service is unavailable.")?;
    let (tx, rx) = mpsc::channel();
    test(provider, tx);
    app.yorus_ai_runtime.key_test = Some(rx);
    app.yorus_ai_runtime.key_message = Some(("Testing the key…".into(), false));
    Ok(())
}

fn refresh_keys(app: &mut PhotocraftApp) {
    if app.yorus_ai_runtime.key_reply.is_some() {
        return;
    }
    if let Some(load) = &app.services.yorus_ai_key_status {
        let (tx, rx) = mpsc::channel();
        load(tx);
        app.yorus_ai_runtime.key_reply = Some(rx);
    } else {
        app.yorus_ai_runtime.keys_loaded = true;
    }
}

fn save_key(app: &mut PhotocraftApp, remove: bool) -> Result<(), String> {
    if app.yorus_ai_runtime.key_reply.is_some() {
        return Err("Wait for the key operation to finish.".into());
    }
    let provider = app.yorus_ai_runtime.key_provider.clone();
    if !["replicate", "byteplus", "google"].contains(&provider.as_str()) {
        return Err("Choose a provider first.".into());
    }
    app.yorus_ai_runtime.key_message = None;
    let key = if remove { String::new() } else { std::mem::take(&mut app.yorus_ai_runtime.key_input).trim().to_owned() };
    if !remove && key.is_empty() {
        return Err("Paste an API key first.".into());
    }
    let save = app.services.yorus_ai_save_key.as_ref().ok_or("The native credential service is unavailable.")?;
    let (tx, rx) = mpsc::channel();
    save(provider, key, tx);
    app.yorus_ai_runtime.key_reply = Some(rx);
    status(app, if remove { "Removing provider key…" } else { "Saving provider key…" }, false);
    Ok(())
}

fn add_reference(app: &mut PhotocraftApp, name: String, bytes: Vec<u8>) -> Result<Value, String> {
    if app.yorus_ai_runtime.references.len() >= MAX_REFS {
        return Err("You can use up to 13 reference images.".into());
    }
    let total = app.yorus_ai_runtime.references.iter().map(|r| r.bytes.len()).sum::<usize>();
    if bytes.len() > MAX_REFERENCE_BYTES.saturating_sub(total) {
        return Err("Reference images together must fit within 64 MiB.".into());
    }
    let image = decode_image(&bytes)?;
    let size = [image.width(), image.height()];
    let name = name.rsplit(['/', '\\']).next().unwrap_or("Reference").chars().take(120).collect();
    app.yorus_ai_runtime.references.push(Reference { name, bytes, size, thumbnail: None });
    Ok(json!({"referenceCount":app.yorus_ai_runtime.references.len()}))
}

pub fn handle(app: &mut PhotocraftApp, id: &str, params: &Value) -> Option<Result<Value, String>> {
    let canonical = id.replace("yorusAi", "yorusai");
    match canonical.as_str() {
        "window.yorusai" | "yorusai.open" => {
            app.ui.yorus_ai.open = true;
            crate::ai_sidebar::open(app, crate::ai_sidebar::Tab::YorusAi);
            Some(Ok(json!({"open":true})))
        }
        "yorusai.inspect" => Some(Ok(json!({"settings":app.ui.yorus_ai,"runtime":app.yorus_ai_runtime.inspect()}))),
        "yorusai.cancel" => {
            if let Some(cancel) = &app.yorus_ai_runtime.cancel {
                cancel.store(true, Ordering::Relaxed);
            }
            Some(Ok(json!({"stopping":app.yorus_ai_runtime.busy()})))
        }
        "yorusai.run" | "yorusai.remix" | "yorusai.upscale" | "yorusai.layers" | "yorusai.extract" => {
            let operation = if canonical == "yorusai.run" {
                match params.get("operation") {
                    Some(value) => match value.as_str().filter(|s| ["remix", "upscale", "layers", "extract"].contains(s)) {
                        Some(value) => value.to_owned(),
                        None => return Some(Err("operation must be remix, upscale, layers or extract.".into())),
                    },
                    None => app.ui.yorus_ai.tab.clone(),
                }
            } else {
                canonical.strip_prefix("yorusai.").unwrap_or("remix").to_owned()
            };
            Some(configure(app, params, &operation).and_then(|()| start(app, &operation)))
        }
        _ => None,
    }
}

fn configure(app: &mut PhotocraftApp, params: &Value, operation: &str) -> Result<(), String> {
    if !params.is_object() {
        return Err("Operation parameters must be an object.".into());
    }
    let mut state = app.ui.yorus_ai.clone();
    if operation == "remix"
        && let Some(model) = params.get("model")
    {
        state.model = model.as_str().ok_or("model must be text.")?.into();
        if !MODELS.iter().any(|(model, _)| *model == state.model) {
            return Err("Choose a supported YorusAi model.".into());
        }
        normalize(&mut state);
    }
    configure_google(&mut state, params, operation)?;
    let fields = match operation {
        "remix" => vec![
            ("prompt", &mut state.prompt),
            ("ratio", &mut state.ratio),
            ("resolution", &mut state.resolution),
            ("quality", &mut state.quality),
            ("background", &mut state.background),
            ("thinking", &mut state.google_thinking),
            ("search", &mut state.google_search),
            ("output", &mut state.google_output),
            ("videoUrl", &mut state.video_url),
        ],
        "layers" if state.layer_engine == NB3 => {
            vec![("prompt", &mut state.layer_prompt), ("resolution", &mut state.tool_resolution), ("names", &mut state.layer_names)]
        }
        "layers" => vec![("prompt", &mut state.layer_prompt), ("resolution", &mut state.layer_resolution)],
        "upscale" => vec![("size", &mut state.upscale_size)],
        "extract" => vec![("kind", &mut state.extract_kind), ("objects", &mut state.extract_objects), ("resolution", &mut state.tool_resolution)],
        _ => Vec::new(),
    };
    for (key, output) in fields {
        if let Some(value) = params.get(key) {
            *output = value.as_str().filter(|s| s.len() <= 64 << 10).ok_or_else(|| format!("{key} must be bounded text."))?.into();
        }
    }
    for (key, output) in [("layerPrompt", &mut state.layer_prompt), ("layerResolution", &mut state.layer_resolution)] {
        if let Some(value) = params.get(key) {
            *output = value.as_str().filter(|s| s.len() <= 64 << 10).ok_or_else(|| format!("{key} must be bounded text."))?.into();
        }
    }
    if operation == "layers" {
        if let Some(value) = params.get("maxLayers") {
            state.layer_max = value
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| (2..=MAX_LAYER_IMAGES).contains(n))
                .ok_or("maxLayers must be a whole number from 2 to 100.")?;
        }
        if let Some(value) = params.get("textLayers") {
            state.layer_text = value.as_bool().ok_or("textLayers must be true or false.")?;
        }
    }
    if let Some(value) = params.get("mode") {
        let new_canvas = match value.as_str() {
            Some("selection") => false,
            Some("canvas") => true,
            _ => return Err("mode must be selection or canvas.".into()),
        };
        if operation == "remix" {
            state.new_canvas = new_canvas;
        } else if operation == "upscale" {
            state.upscale_new_canvas = new_canvas;
        } else if new_canvas {
            return Err("Layers and Extract use the captured area of the original canvas.".into());
        }
    }
    if operation == "remix"
        && let Some(value) = params.get("fit")
    {
        state.grow_document = match value.as_str() {
            Some("grow") => true,
            Some("exact") => false,
            _ => return Err("fit must be grow or exact.".into()),
        };
    }
    for (key, output) in [("width", &mut state.width), ("height", &mut state.height), ("scaleFactor", &mut state.scale_factor)] {
        if let Some(value) = params.get(key) {
            *output = value.as_u64().and_then(|n| u32::try_from(n).ok()).ok_or_else(|| format!("{key} must be a positive integer."))?;
        }
    }
    if !MODELS.iter().any(|(model, _)| *model == state.model) {
        return Err("Choose a supported YorusAi model.".into());
    }
    if operation == "remix" && !ratios(&state.model).contains(&state.ratio.as_str()) {
        return Err("This model does not support the requested ratio.".into());
    }
    if operation == "remix" && !resolutions(&state.model).contains(&state.resolution.as_str()) {
        return Err("This model does not support the requested resolution.".into());
    }
    if !(2..=8).contains(&state.scale_factor) {
        return Err("Upscale factor must be between 2 and 8.".into());
    }
    let allowed_quality: &[&str] = if state.model == "ideogram-4-5-precise-edit" { &["very_low", "low", "medium", "high"] } else { &["low", "medium", "high"] };
    if operation == "remix" && !allowed_quality.contains(&state.quality.as_str()) {
        return Err("This model does not support the requested quality.".into());
    }
    if operation == "remix" && state.new_canvas && state.model == "ideogram-4-5-precise-edit" {
        return Err("Ideogram Precise Edit requires a selected area.".into());
    }
    if state.model == "ideogram-4-5-precise-edit"
        && let Some(quality) = params.get("quality").and_then(Value::as_str)
    {
        state.ideogram_quality = quality.into();
    }
    if operation == "layers" && state.layer_engine != NB3 && !["1K", "1.5K", "2K"].contains(&state.layer_resolution.as_str()) {
        return Err("Layer resolution must be 1K, 1.5K or 2K.".into());
    }
    if operation == "remix" && !BACKGROUNDS.contains(&state.background.as_str()) {
        return Err("background must be opaque, transparent or auto.".into());
    }
    check_google(&state, operation)?;
    let guide = match params.get("guide") {
        None => app.yorus_ai_runtime.guide,
        Some(_) if operation != "remix" => return Err("guide is a remix option.".into()),
        Some(Value::Null) => None,
        Some(value) => {
            let layer = value.as_u64().ok_or("guide must be a layer id or null.")?;
            let active = app.session.active().ok_or("Open an image first.")?;
            if active.doc.layer(photocraft_doc::LayerId(layer)).is_none() {
                return Err("guide must be the id of a layer in the active document.".into());
            }
            if !guide_possible(&state) {
                return Err("Guide marks need a selected-area edit drawn as one picture, with a model other than Ideogram.".into());
            }
            Some((active.doc.id.0, layer))
        }
    };
    state.open = true;
    state.tab = operation.into();
    app.ui.yorus_ai = state;
    app.yorus_ai_runtime.guide = guide;
    Ok(())
}

/// The engine choice, switches and counts of the Google options in `params`.
fn configure_google(state: &mut State, params: &Value, operation: &str) -> Result<(), String> {
    if let Some(value) = params.get("engine") {
        let engine = value.as_str().ok_or("engine must be text.")?;
        match (operation, engine) {
            ("upscale", "crystal" | NB3) => state.upscale_engine = engine.into(),
            ("layers", "seedream" | NB3) => state.layer_engine = engine.into(),
            _ => return Err("engine must be crystal or nano-banana-3 to upscale, seedream or nano-banana-3 for layers.".into()),
        }
    }
    let flags: Vec<(&str, &mut bool)> = match operation {
        "remix" => vec![
            ("png", &mut state.google_png),
            ("hardMask", &mut state.google_mask),
            ("keep", &mut state.google_keep),
            ("continue", &mut state.google_continue),
        ],
        "extract" => vec![("centered", &mut state.extract_centered), ("grayDepth", &mut state.depth_gray)],
        _ => Vec::new(),
    };
    for (key, output) in flags {
        if let Some(value) = params.get(key) {
            *output = value.as_bool().ok_or_else(|| format!("{key} must be true or false."))?;
        }
    }
    if operation == "remix"
        && let Some(value) = params.get("frames")
    {
        state.animation_frames = value.as_u64().filter(|n| [4, 9, 16].contains(n)).and_then(|n| u32::try_from(n).ok()).ok_or("frames must be 4, 9 or 16.")?;
    }
    if operation == "layers"
        && let Some(value) = params.get("layers")
    {
        state.layer_count =
            value.as_u64().and_then(|n| u32::try_from(n).ok()).filter(|n| (2..=8).contains(n)).ok_or("layers must be a whole number from 2 to 8.")?;
    }
    Ok(())
}

/// Refuse Google options no request could use.
fn check_google(s: &State, operation: &str) -> Result<(), String> {
    let tool_sizes = ["1K", "2K", "4K"];
    match operation {
        "remix" if !["minimal", "medium", "high"].contains(&s.google_thinking.as_str()) => Err("thinking must be minimal, medium or high.".into()),
        "remix" if !["off", "web", "web_image"].contains(&s.google_search.as_str()) => Err("search must be off, web or web_image.".into()),
        "remix" if !["image", "animation", "svg"].contains(&s.google_output.as_str()) => Err("output must be image, animation or svg.".into()),
        "remix" if s.google_output == "svg" && s.model != NB3 => Err("Layered SVG needs Nano Banana 3.".into()),
        "remix" if s.video_url.len() > 512 => Err("videoUrl must be a YouTube link of at most 512 characters.".into()),
        "upscale" if !["2K", "4K", "8K"].contains(&s.upscale_size.as_str()) => Err("size must be 2K, 4K or 8K.".into()),
        "layers" if s.layer_engine == NB3 && !tool_sizes.contains(&s.tool_resolution.as_str()) => Err("Nano Banana 3 layers use 1K, 2K or 4K.".into()),
        "extract" if !["objects", "depth", "normals", "segmentation"].contains(&s.extract_kind.as_str()) => {
            Err("kind must be objects, depth, normals or segmentation.".into())
        }
        "extract" if !tool_sizes.contains(&s.tool_resolution.as_str()) => Err("resolution must be 1K, 2K or 4K.".into()),
        "extract" if s.extract_objects.split(['\n', ',', ';']).filter(|name| !name.trim().is_empty()).count() > 10 => {
            Err("Extract at most 10 objects at a time.".into())
        }
        _ => Ok(()),
    }
}

fn string_options(ui: &mut egui::Ui, id: &str, label: &str, current: &mut String, options: &[&str]) -> bool {
    ui.label(label);
    let labels: Vec<String> = options
        .iter()
        .map(|v| match *v {
            "auto" => "Auto".into(),
            "opaque" => "Opaque".into(),
            "transparent" => "Transparent (PNG with alpha)".into(),
            "very_low" => "Very low".into(),
            "low" => "Low".into(),
            "medium" => "Medium".into(),
            "high" => "High".into(),
            "768sq" => "768 px".into(),
            "1k" => "1K".into(),
            "1.5k" => "1.5K".into(),
            "2k" => "2K".into(),
            "4k" => "4K".into(),
            other => other.into(),
        })
        .collect();
    let choices: Vec<(String, &str)> = options.iter().zip(labels.iter()).map(|(value, label)| ((*value).into(), label.as_str())).collect();
    let width = ui.available_width();
    crate::widgets::dropdown(ui, id, label, current, &choices, width)
}

fn preset_size(state: &State) -> [u32; 2] {
    // Auto keeps the canvas size typed in; a ratio sets it from the resolution's long edge.
    if state.ratio == "auto" {
        return [state.width, state.height];
    }
    let edge = match state.resolution.to_lowercase().as_str() {
        "768sq" => 768.0,
        "1.5k" => 1536.0,
        "2k" => 2048.0,
        "4k" => 4096.0,
        "8k" => 8192.0,
        _ => 1024.0,
    };
    let ratio = state
        .ratio
        .split_once(':')
        .and_then(|(w, h)| Some(w.parse::<f64>().ok()? / h.parse::<f64>().ok()?))
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(1.0);
    if ratio >= 1.0 { [edge as u32, (edge / ratio).round().max(1.0) as u32] } else { [(edge * ratio).round().max(1.0) as u32, edge as u32] }
}

fn make_prompt(builder: &PromptBuilder) -> String {
    let preservation = "Preserve the exact composition, camera, geometry, proportions, openings, and existing objects. Do not add, remove, or reposition design elements; transform their representation only.";
    if builder.style_reference {
        format!(
            "IMAGE A is a {} of a {}. IMAGE B is the first additional reference. Use IMAGE B only for visualization style, lighting, palette, rendering technique, and mood. Do not copy its design, forms, or materials.\n\n{}\n\nARCHITECTURE STYLE: {}\nMATERIALS: {}",
            builder.input, builder.project, preservation, builder.style, builder.materials
        )
    } else {
        format!(
            "Transform the provided {} into a {} of a {}.\n\n{}\n\nLIGHTING: {}\nARCHITECTURE STYLE: {}\nMATERIALS: {}\nATMOSPHERE: {}",
            builder.input, builder.output, builder.project, preservation, builder.lighting, builder.style, builder.materials, builder.atmosphere
        )
    }
}

fn builder_ui(ui: &mut egui::Ui, state: &mut State, references: usize) {
    ui.collapsing("Prompt builder", |ui| {
        let builder = &mut state.builder;
        for (label, value) in [
            ("Input image", &mut builder.input),
            ("Project", &mut builder.project),
            ("Turn into", &mut builder.output),
            ("Lighting", &mut builder.lighting),
            ("Architecture style", &mut builder.style),
            ("Materials", &mut builder.materials),
            ("Atmosphere", &mut builder.atmosphere),
        ] {
            ui.label(label);
            ui.add(egui::TextEdit::singleline(value).desired_width(f32::INFINITY).char_limit(500));
        }
        crate::widgets::checkbox(ui, &mut builder.style_reference, "Use first reference for visual style");
        if builder.style_reference && references == 0 {
            ui.small("Add a reference image to use style transfer.");
        }
        if ui.add_enabled(!builder.style_reference || references > 0, egui::Button::new("Use this prompt")).clicked() {
            state.prompt = make_prompt(builder);
        }
    });
}

fn reference_ui(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let t = crate::ai_sidebar::palette(ui);
    ui.horizontal(|ui| {
        ui.label("References");
        ui.label(egui::RichText::new(format!("{}/13", app.yorus_ai_runtime.references.len())).color(t.text_faint));
    });
    let mut remove = None;
    for (index, reference) in app.yorus_ai_runtime.references.iter_mut().enumerate() {
        ui.push_id(index, |ui| {
            ui.horizontal(|ui| {
                if reference.thumbnail.is_none()
                    && let Ok(image) = decode_image(&reference.bytes)
                {
                    let pixels = image.to_rgba8();
                    let width = image.width();
                    let height = image.height();
                    let scale = 48.0 / f64::from(width.max(height).max(1));
                    let tw = (f64::from(width) * scale).round().max(1.0) as usize;
                    let th = (f64::from(height) * scale).round().max(1.0) as usize;
                    let mut preview = Vec::with_capacity(tw.saturating_mul(th).saturating_mul(4));
                    for y in 0..th {
                        for x in 0..tw {
                            let sy = ((y as f64 / th as f64) * f64::from(height)).floor() as usize;
                            let sx = ((x as f64 / tw as f64) * f64::from(width)).floor() as usize;
                            let at = sy.saturating_mul(width as usize).saturating_add(sx).saturating_mul(4);
                            preview.extend_from_slice(pixels.get(at..at.saturating_add(4)).unwrap_or(&[0, 0, 0, 0]));
                        }
                    }
                    reference.thumbnail = Some(ui.ctx().load_texture(
                        format!("yorus-reference-{index}"),
                        egui::ColorImage::from_rgba_unmultiplied([tw, th], &preview),
                        egui::TextureOptions::LINEAR,
                    ));
                }
                if let Some(texture) = &reference.thumbnail {
                    ui.image((texture.id(), texture.size_vec2()));
                }
                ui.vertical(|ui| {
                    let width = (ui.available_width() - 34.0).max(40.0);
                    crate::widgets::elided_label(ui, &reference.name, width);
                    ui.small(format!("{} × {}", reference.size[0], reference.size[1]));
                });
                if ui.small_button("×").on_hover_text("Remove reference").clicked() {
                    remove = Some(index);
                }
            });
        });
    }
    if let Some(index) = remove {
        app.yorus_ai_runtime.references.remove(index);
    }
    ui.horizontal_wrapped(|ui| {
        if ui.add_enabled(app.yorus_ai_runtime.references.len() < MAX_REFS && !app.file_dialog_open(), egui::Button::new("Add image…")).clicked()
            && let Err(error) = app.pick_file_bytes_filtered(&["png", "jpg", "jpeg", "webp"], add_reference)
        {
            status(app, error, true);
        }
        let can_capture = app.session.active().is_some() && app.yorus_ai_runtime.references.len() < MAX_REFS;
        if ui.add_enabled(can_capture, egui::Button::new("From canvas")).clicked() {
            let result = app.run("ai.capture", json!({})).and_then(|value| {
                let data = value.get("reference").and_then(Value::as_str).ok_or("Capture returned no reference.")?;
                let bytes = STANDARD.decode(data).map_err(|e| e.to_string())?;
                add_reference(app, "Canvas reference".into(), bytes)
            });
            if let Err(error) = result {
                status(app, error, true);
            }
        }
    });
}

fn key_ui(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    let t = crate::ai_sidebar::palette(ui);
    ui.label(egui::RichText::new("API keys").font(crate::theme::semibold(16.0)));
    ui.label("Use your own provider accounts. Keys are kept by the native credential service.");
    let current = app.yorus_ai_runtime.key_provider.clone();
    if !["replicate", "byteplus", "google"].contains(&app.yorus_ai_runtime.key_provider.as_str()) {
        app.yorus_ai_runtime.key_provider = "google".into();
    }
    let options = [("google".into(), "Google AI Studio"), ("replicate".into(), "Replicate"), ("byteplus".into(), "BytePlus ModelArk")];
    let width = ui.available_width();
    crate::widgets::dropdown(ui, "yorus-key-provider", "Provider", &mut app.yorus_ai_runtime.key_provider, &options, width);
    if current != app.yorus_ai_runtime.key_provider {
        app.yorus_ai_runtime.key_input.clear();
        app.yorus_ai_runtime.key_message = None;
    }
    let provider = app.yorus_ai_runtime.key_provider.clone();
    let saved = has_key(app.yorus_ai_runtime.keys, &provider);
    ui.colored_label(t.text_dim, if saved { "Key saved" } else { "No key saved" });
    ui.small(match provider.as_str() {
        "byteplus" => "Seedream 5.5 and Layer Separation. Activate Seedream 5.5 in the ModelArk console first.",
        "google" => "Nano Banana 3, 2.1, 2 and Pro: generation and edits, upscaling to 8K, layers, layered SVG, cutouts, depth, normals and segmentation. Create a key at aistudio.google.com/apikey.",
        _ => "Nano Banana, Ideogram, FLUX, Seedream 5.0 Pro and Crystal Upscale",
    });
    ui.add(
        egui::TextEdit::singleline(&mut app.yorus_ai_runtime.key_input).password(true).hint_text("Paste API key").char_limit(4096).desired_width(f32::INFINITY),
    );
    let working = app.yorus_ai_runtime.key_reply.is_some();
    let testing = app.yorus_ai_runtime.key_test.is_some();
    ui.horizontal_wrapped(|ui| {
        if ui.add_enabled(!working, egui::Button::new("Save key")).clicked()
            && let Err(error) = save_key(app, false)
        {
            status(app, error, true);
        }
        if ui.add_enabled(!working, egui::Button::new("Remove")).clicked()
            && let Err(error) = save_key(app, true)
        {
            status(app, error, true);
        }
        if ui.add_enabled(!working, egui::Button::new("Refresh")).clicked() {
            refresh_keys(app);
        }
        if ui
            .add_enabled(!working && !testing && saved, egui::Button::new("Test key"))
            .on_hover_text("Checks the saved key with the provider; nothing is generated or billed.")
            .clicked()
            && let Err(error) = test_key(app)
        {
            status(app, error, true);
        }
        if working || testing {
            ui.spinner();
        }
    });
    if provider == "google" && saved {
        let idle = !app.yorus_ai_runtime.busy() && !app.codex_runtime.busy() && app.yorus_ai_runtime.pending.is_empty();
        if ui
            .add_enabled(idle && app.services.yorus_ai_generate.is_some(), egui::Button::new(format!("Test image (1K, {})", nb3_price("1K", 1))))
            .on_hover_text("Generates one 1K Nano Banana 3 picture into a new canvas, billed to your Google account.")
            .clicked()
            && let Err(error) = test_image(app)
        {
            status(app, error, true);
        }
    }
    if let Some((message, failed)) = &app.yorus_ai_runtime.key_message {
        ui.colored_label(if *failed { t.danger } else { t.text_dim }, message.as_str());
    }
    if ui.button("Back to tools").clicked() {
        app.yorus_ai_runtime.show_keys = false;
        app.yorus_ai_runtime.key_input.clear();
    }
}

/// Draw inside the shared native AI sidebar. No separate window or web content is created.
pub fn panel(app: &mut PhotocraftApp, ui: &mut egui::Ui) {
    app.ui.yorus_ai.open = true;
    let t = crate::ai_sidebar::palette(ui);
    ui.spacing_mut().item_spacing = egui::vec2(8.0, 10.0);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("YorusAi").font(crate::theme::semibold(20.0)).color(t.text));
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.button("API keys").clicked() {
                app.yorus_ai_runtime.show_keys = !app.yorus_ai_runtime.show_keys;
                refresh_keys(app);
            }
        });
    });
    ui.label(egui::RichText::new("Direct image tools").color(t.text_dim));
    if !app.ui.yorus_ai.status.is_empty() {
        ui.label(egui::RichText::new(&app.ui.yorus_ai.status).color(if app.ui.yorus_ai.error { t.danger } else { t.text_dim }));
    }
    if app.yorus_ai_runtime.busy() {
        ui.horizontal(|ui| {
            ui.spinner();
            if ui.button("Stop").clicked() {
                if let Some(cancel) = &app.yorus_ai_runtime.cancel {
                    cancel.store(true, Ordering::Relaxed);
                }
                status(app, "Stopping provider request…", false);
            }
        });
    }
    if !app.yorus_ai_runtime.pending.is_empty() {
        ui.label(format!("{} retained result(s)", app.yorus_ai_runtime.pending.len()));
        ui.horizontal_wrapped(|ui| {
            if ui.button("Retry placement").clicked() {
                place_pending(app);
            }
            if ui.button("Open in new canvases").clicked() {
                if let Some(placement) = &mut app.yorus_ai_runtime.placement {
                    placement.target = None;
                }
                place_pending(app);
            }
            if ui.button("Discard").clicked() {
                app.yorus_ai_runtime.pending.clear();
            }
        });
    }
    egui::ScrollArea::vertical().id_salt("yorus-ai-body").auto_shrink([false, false]).show(ui, |ui| {
        if app.yorus_ai_runtime.show_keys {
            key_ui(app, ui);
            return;
        }
        let busy = app.yorus_ai_runtime.busy() || app.codex_runtime.busy();
        let mut state = app.ui.yorus_ai.clone();
        normalize(&mut state);
        ui.horizontal_wrapped(|ui| {
            for (id, label) in [("remix", "Remix"), ("upscale", "Upscale"), ("layers", "Layers"), ("extract", "Extract")] {
                if ui
                    .add(egui::Button::new(label).fill(if state.tab == id { t.hover } else { t.canvas }).stroke(egui::Stroke::NONE).corner_radius(t.radius_lg))
                    .clicked()
                {
                    state.tab = id.into();
                }
            }
        });
        crate::widgets::hairline(ui);
        let operation = state.tab.clone();
        let mut run = false;
        ui.add_enabled_ui(!busy, |ui| match operation.as_str() {
            "upscale" => upscale_ui(ui, &mut state),
            "layers" => layers_ui(ui, &mut state),
            "extract" => extract_ui(ui, &mut state),
            _ => remix_ui(ui, &mut state, &app.yorus_ai_runtime),
        });
        app.ui.yorus_ai = state.clone();
        if operation == "remix" {
            guide_ui(app, ui);
            reference_ui(app, ui);
            if state.model == "ideogram-4-5-precise-edit" {
                ui.small("Ideogram uses up to 3 references with a selection mask, or 4 without one.");
            } else if matches!(state.model.as_str(), "flux-3" | "seedream-5.5")
                && app.yorus_ai_runtime.references.len() > if state.new_canvas { 10 } else { 9 }
            {
                ui.small("This model uses the first 10 input images, including the selected area.");
            }
        }
        if !(operation == "remix" && fresh_canvas(&state)) {
            source_ui(app, ui, &state, &operation);
        }
        let route = route(&state, &operation, app.yorus_ai_runtime.keys);
        ui.small(format!("Billed to your {} API account.", provider_name(route)));
        if operation == "remix" && state.model == "nano-banana-2.1" {
            ui.small("Automatically retries once with Nano Banana 2 if the primary model fails.");
        }
        let enabled = !busy
            && app.yorus_ai_runtime.pending.is_empty()
            && app.services.yorus_ai_generate.is_some()
            && has_key(app.yorus_ai_runtime.keys, route)
            && (operation != "remix" || !state.prompt.trim().is_empty());
        let label = match operation.as_str() {
            "upscale" => "Upscale selection",
            "layers" => "Separate layers",
            "extract" => "Extract",
            _ => "Generate remix",
        };
        ui.add_enabled_ui(enabled, |ui| {
            let width = ui.available_width();
            run = ui.add_sized([width, 36.0], egui::Button::new(egui::RichText::new(label).color(t.canvas)).fill(t.text).corner_radius(t.radius_lg)).clicked();
        });
        if !has_key(app.yorus_ai_runtime.keys, route) && ui.button(format!("Add {} key", provider_name(route))).clicked() {
            app.yorus_ai_runtime.show_keys = true;
            app.yorus_ai_runtime.key_provider = route.into();
        }
        if run && let Err(error) = start(app, &operation) {
            status(app, error, true);
        }
    });
}

/// The area an operation reads: the selection, or the visible canvas for Layers and Extract.
fn source_ui(app: &PhotocraftApp, ui: &mut egui::Ui, state: &State, operation: &str) {
    let t = crate::ai_sidebar::palette(ui);
    let Some(document) = app.session.active() else {
        ui.label("Open an image first.");
        return;
    };
    let area = document.doc.selection.as_ref().map(|s| s.content_bounds().intersect(&document.doc.bounds()));
    if let Some(area) = area.filter(|r| !r.is_empty()) {
        ui.small(format!("Selection: {} × {} px at ({}, {})", area.width(), area.height(), area.x0, area.y0));
        if operation == "upscale" && state.upscale_new_canvas && state.upscale_engine != NB3 {
            ui.small(format!(
                "New canvas: {} × {} px",
                u64::from(area.width()) * u64::from(state.scale_factor),
                u64::from(area.height()) * u64::from(state.scale_factor)
            ));
        }
    } else if ["layers", "extract"].contains(&operation) {
        ui.small(format!("Canvas: {} × {} px", document.doc.size.width, document.doc.size.height));
    } else {
        ui.label(egui::RichText::new("Select an area on the canvas first.").color(t.text_dim));
    }
}

fn remix_ui(ui: &mut egui::Ui, state: &mut State, runtime: &Runtime) {
    ui.label("Model");
    let labels: Vec<(String, String)> = MODELS
        .iter()
        .map(|(id, label)| {
            let available = has_key(runtime.keys, provider(id, runtime.keys));
            ((*id).into(), if available { (*label).into() } else { format!("{label} · add key") })
        })
        .collect();
    let options: Vec<(String, &str)> = labels.iter().map(|(id, label)| (id.clone(), label.as_str())).collect();
    let width = ui.available_width();
    let changed_model = crate::widgets::dropdown(ui, "yorus-model", "Model", &mut state.model, &options, width);
    normalize(state);
    let previous_destination = state.new_canvas;
    let svg = state.model == NB3 && state.google_output == "svg";
    ui.add_enabled_ui(state.model != "ideogram-4-5-precise-edit" && !svg, |ui| {
        crate::widgets::checkbox(ui, &mut state.new_canvas, "Generate into a new canvas");
    });
    if svg {
        ui.small("A layered SVG opens as its own document.");
    } else if state.new_canvas {
        ui.small("Uses your prompt and additional references.");
    } else {
        crate::widgets::checkbox(ui, &mut state.grow_document, "Grow canvas to fit").on_hover_text(
            "When the result has more pixels than the selection, enlarge the whole canvas instead of shrinking the result. The layer keeps its place and size.",
        );
        ui.small("A result smaller than the selection is enlarged to fill it.");
    }
    if state.model == "ideogram-4-5-precise-edit" {
        ui.small("Edits the selection's exact shape and keeps its original framing.");
        string_options(ui, "yorus-ideogram-quality", "Quality", &mut state.ideogram_quality, &["very_low", "low", "medium", "high"]);
    } else {
        let changed_resolution = string_options(ui, "yorus-resolution", "Resolution", &mut state.resolution, resolutions(&state.model));
        let changed_ratio = string_options(ui, "yorus-ratio", "Aspect ratio", &mut state.ratio, &ratios(&state.model));
        if state.ratio == "auto" && (state.model == "seedream-5.5" || is_google(&state.model)) {
            ui.small("Auto follows the selection or canvas shape.");
        }
        if state.model == "seedream-5.5" {
            string_options(ui, "yorus-background", "Background", &mut state.background, BACKGROUNDS);
            if state.background == "transparent" {
                ui.small("Returns a PNG with alpha: sprites, icons and effect textures.");
            }
            if provider(&state.model, runtime.keys) == "replicate" {
                ui.small("Seedream 5.5 needs a BytePlus key; with Replicate this runs Seedream 5.0 Pro.");
            }
        }
        if is_google(&state.model) {
            google_ui(ui, state, runtime);
        }
        if state.new_canvas && !svg {
            if changed_model || changed_ratio || changed_resolution || state.new_canvas != previous_destination {
                [state.width, state.height] = preset_size(state);
            }
            ui.label("Canvas size");
            ui.horizontal(|ui| {
                ui.add(egui::DragValue::new(&mut state.width).range(1..=30_000).suffix(" px"));
                ui.label("×");
                ui.add(egui::DragValue::new(&mut state.height).range(1..=30_000).suffix(" px"));
            });
        }
    }
    ui.label("Prompt");
    ui.add(
        egui::TextEdit::multiline(&mut state.prompt)
            .hint_text("Describe the image or edit…")
            .desired_rows(5)
            .desired_width(f32::INFINITY)
            .char_limit(if state.model == "seedream-5.5" { 4000 } else { 16000 }),
    );
    builder_ui(ui, state, runtime.references.len());
}

/// Google AI Studio's options for the Nano Banana models.
fn google_ui(ui: &mut egui::Ui, state: &mut State, runtime: &Runtime) {
    let nb3 = state.model == NB3;
    let pro = state.model == "google-nano-banana-pro";
    let mut outputs = vec![("image".to_owned(), "Image"), ("animation".to_owned(), "Animation (flipbook frames)")];
    if nb3 {
        outputs.push(("svg".to_owned(), "Layered SVG"));
    }
    ui.label("Output");
    let width = ui.available_width();
    crate::widgets::dropdown(ui, "yorus-google-output", "Output", &mut state.google_output, &outputs, width);
    match state.google_output.as_str() {
        "animation" => {
            ui.label("Frames");
            let width = ui.available_width();
            crate::widgets::dropdown(
                ui,
                "yorus-google-frames",
                "Frames",
                &mut state.animation_frames,
                &[(4, "4 (2 × 2)"), (9, "9 (3 × 3)"), (16, "16 (4 × 4)")],
                width,
            );
            ui.small("Drawn as one flipbook sheet, cut into frame layers and played in the Animation Preview.");
        }
        "svg" => {
            ui.small("Draws the prompt as editable SVG shapes and text in named groups.");
        }
        _ => {}
    }
    if nb3 {
        string_options(ui, "yorus-google-background", "Background", &mut state.background, BACKGROUNDS);
    }
    if !pro {
        let levels = [
            ("minimal".to_owned(), "Minimal (fastest)"),
            ("medium".to_owned(), if nb3 { "Medium" } else { "Model default" }),
            ("high".to_owned(), "High (best layout and text)"),
        ];
        ui.label("Thinking");
        let width = ui.available_width();
        crate::widgets::dropdown(ui, "yorus-google-thinking", "Thinking", &mut state.google_thinking, &levels, width);
    }
    let mut searches = vec![("off".to_owned(), "Off"), ("web".to_owned(), "Google Search")];
    if !pro {
        searches.push(("web_image".to_owned(), "Google Search and Image Search"));
    }
    ui.label("Search grounding");
    let width = ui.available_width();
    crate::widgets::dropdown(ui, "yorus-google-search", "Search grounding", &mut state.google_search, &searches, width);
    crate::widgets::checkbox(ui, &mut state.google_png, "Lossless PNG output");
    if nb3 && !state.new_canvas && state.google_output == "image" {
        crate::widgets::checkbox(ui, &mut state.google_mask, "Hard mask: only the selection may change")
            .on_hover_text("Also sends the surroundings for context; every pixel outside the selection stays exactly as it was.");
    }
    ui.label("Video · optional YouTube link");
    ui.add(egui::TextEdit::singleline(&mut state.video_url).hint_text("https://www.youtube.com/watch?v=…").char_limit(512).desired_width(f32::INFINITY));
    crate::widgets::checkbox(ui, &mut state.google_keep, "Keep at Google for follow-up edits")
        .on_hover_text("Google stores each request so the next one can continue it. Off, nothing is kept.");
    ui.add_enabled_ui(state.google_keep && !runtime.last_interaction.is_empty(), |ui| {
        crate::widgets::checkbox(ui, &mut state.google_continue, "Continue editing the last result");
    });
    if nb3 {
        ui.small(format!("{} per picture at {}.", nb3_price(&state.resolution, 1), state.resolution));
    }
    if !runtime.notes.is_empty() {
        ui.collapsing("Model notes and sources", |ui| {
            ui.small(runtime.notes.as_str());
        });
    }
}

fn upscale_ui(ui: &mut egui::Ui, state: &mut State) {
    ui.label(egui::RichText::new("Upscale").font(crate::theme::semibold(16.0)));
    ui.label("Restore detail in the selected area.");
    let engines = [("crystal".to_owned(), "Crystal Upscale · Replicate"), (NB3.to_owned(), "Nano Banana 3 · Google")];
    ui.label("Upscaler");
    let width = ui.available_width();
    crate::widgets::dropdown(ui, "yorus-upscale-engine", "Upscaler", &mut state.upscale_engine, &engines, width);
    if state.upscale_engine == NB3 {
        string_options(ui, "yorus-upscale-size", "Size", &mut state.upscale_size, &["2K", "4K", "8K"]);
        ui.small(format!("{} per picture. 8K from a small selection is made through 2K first (two pictures).", nb3_price(&state.upscale_size, 1)));
    } else {
        let choices = (2..=8).map(|factor| (factor, format!("{factor}×"))).collect::<Vec<_>>();
        let options = choices.iter().map(|(n, label)| (*n, label.as_str())).collect::<Vec<_>>();
        ui.label("Scale factor");
        let width = ui.available_width();
        crate::widgets::dropdown(ui, "yorus-upscale-factor", "Scale factor", &mut state.scale_factor, &options, width);
    }
    crate::widgets::checkbox(ui, &mut state.upscale_new_canvas, "Open at larger size in a new canvas");
    if !state.upscale_new_canvas {
        crate::widgets::checkbox(ui, &mut state.grow_document, "Grow canvas to fit")
            .on_hover_text("Keep every upscaled pixel: the whole canvas is enlarged and the layer keeps its place and size.");
        ui.small(if state.grow_document {
            "The canvas is enlarged as a whole; the layer keeps its place and size."
        } else {
            "The new layer fills the original selected rectangle."
        });
    }
}

fn layers_ui(ui: &mut egui::Ui, state: &mut State) {
    ui.label(egui::RichText::new("Layer Separation").font(crate::theme::semibold(16.0)));
    ui.label("Separate subjects, text, background and decorations into positioned layers.");
    ui.small("Uses the selected area when present, otherwise the visible canvas.");
    let engines = [("seedream".to_owned(), "Seedream 5.5 · BytePlus"), (NB3.to_owned(), "Nano Banana 3 · Google")];
    ui.label("Separator");
    let width = ui.available_width();
    crate::widgets::dropdown(ui, "yorus-layers-engine", "Separator", &mut state.layer_engine, &engines, width);
    ui.label("Instructions · optional");
    ui.add(
        egui::TextEdit::multiline(&mut state.layer_prompt)
            .hint_text("Separate all main subjects and background…")
            .desired_rows(4)
            .desired_width(f32::INFINITY)
            .char_limit(4000),
    );
    if state.layer_engine == NB3 {
        ui.label("Layers");
        ui.add(egui::Slider::new(&mut state.layer_count, 2..=8).text("layers"));
        ui.small("Layer 0 is the background with the foreground removed and filled in; the others are transparent, full-size and registered.");
        ui.label("Layer names · optional, one per line after the background");
        ui.add(egui::TextEdit::multiline(&mut state.layer_names).hint_text("sofa\nlamp\nplant").desired_rows(3).desired_width(f32::INFINITY).char_limit(2000));
        string_options(ui, "yorus-layers-google-size", "Output resolution", &mut state.tool_resolution, &["1K", "2K", "4K"]);
        ui.small(format!("{} for {} pictures.", nb3_price(&state.tool_resolution, state.layer_count as usize), state.layer_count));
    } else {
        string_options(ui, "yorus-layers-size", "Output resolution", &mut state.layer_resolution, &["1K", "1.5K", "2K"]);
        ui.label("Most layers");
        ui.add(egui::Slider::new(&mut state.layer_max, 2..=MAX_LAYER_IMAGES).text("images"));
        ui.small("The base counts as one; each returned layer is billed.");
        crate::widgets::checkbox(ui, &mut state.layer_text, "Name text layers by their text")
            .on_hover_text("Seedream reads the text in each text layer and names the layer after it.");
    }
}

fn extract_ui(ui: &mut egui::Ui, state: &mut State) {
    ui.label(egui::RichText::new("Extract").font(crate::theme::semibold(16.0)));
    ui.label("Cutouts, depth, surface normals and segmentation with Nano Banana 3.");
    ui.small("Uses the selected area when present, otherwise the visible canvas; results are added as layers registered to it.");
    let kinds = [
        ("objects".to_owned(), "Object cutouts"),
        ("depth".to_owned(), "Depth map"),
        ("normals".to_owned(), "Surface normals"),
        ("segmentation".to_owned(), "Instance segmentation"),
    ];
    ui.label("Extract");
    let width = ui.available_width();
    crate::widgets::dropdown(ui, "yorus-extract-kind", "Extract", &mut state.extract_kind, &kinds, width);
    let mut pictures = 1;
    match state.extract_kind.as_str() {
        "objects" => {
            ui.label("Objects · one per line, at most 10");
            ui.add(
                egui::TextEdit::multiline(&mut state.extract_objects).hint_text("main subject").desired_rows(3).desired_width(f32::INFINITY).char_limit(1200),
            );
            crate::widgets::checkbox(ui, &mut state.extract_centered, "Centre each on its own new canvas");
            ui.small("Each object comes on a transparent background, in place unless centred.");
            pictures = state.extract_objects.split(['\n', ',', ';']).filter(|name| !name.trim().is_empty()).count().max(1);
        }
        "depth" => {
            crate::widgets::checkbox(ui, &mut state.depth_gray, "Also add a grayscale depth layer (near light, far dark)");
            ui.small("A metric rainbow map: black at 0 m through red, yellow, green and blue to pale pink at 50 m; the sky is white.");
        }
        "normals" => {
            ui.small("Camera-space normals: surfaces facing left are red, up green, toward you blue.");
        }
        _ => {
            ui.label("What to segment · optional");
            ui.add(
                egui::TextEdit::multiline(&mut state.extract_objects).hint_text("people, cars").desired_rows(2).desired_width(f32::INFINITY).char_limit(1200),
            );
            ui.small("Each instance gets its own flat colour on black.");
        }
    }
    string_options(ui, "yorus-extract-size", "Output resolution", &mut state.tool_resolution, &["1K", "2K", "4K"]);
    ui.small(format!("{} for {pictures} picture(s).", nb3_price(&state.tool_resolution, pictures)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use photocraft_geom::Rect;
    use photocraft_raster::Surface;

    fn png(color: [u8; 4]) -> Vec<u8> {
        let image = Image::from_raw(3, 2, ChannelLayout::Rgba, SampleType::U8, color.repeat(6)).unwrap();
        photocraft_codecs::encode(&image, Format::Png, &Default::default()).unwrap()
    }

    fn result(name: &str, z_index: i32) -> DirectImage {
        DirectImage { bytes: png([20, 180, 90, 255]), name: name.into(), z_index, ..Default::default() }
    }

    fn app(generate: impl Fn(DirectRequest, Sender<DirectEvent>) + 'static) -> PhotocraftApp {
        let mut app =
            PhotocraftApp::new(photocraft_engine::Session::new(), crate::Services { yorus_ai_generate: Some(Box::new(generate)), ..Default::default() });
        app.run("file.new", json!({"width":40,"height":30})).unwrap();
        app.run("select.rect", json!({"x":5,"y":7,"width":12,"height":10})).unwrap();
        app.yorus_ai_runtime.keys = DirectKeys { replicate: true, byteplus: true, google: true };
        app.yorus_ai_runtime.keys_loaded = true;
        app.ui.yorus_ai.prompt = "Restyle the selected image".into();
        app
    }

    fn ready_app() -> PhotocraftApp {
        app(|_, sender| sender.send(DirectEvent::Completed(vec![result("YorusAi result", 0)])).unwrap())
    }

    #[test]
    fn selected_result_keeps_original_geometry_and_source_pixels_in_one_undo() {
        let mut app = app(|request, sender| {
            assert_eq!(request.operation, "remix");
            assert_eq!(request.input_size, [12, 10]);
            let reference = decode_image(request.reference.as_ref().unwrap()).unwrap();
            assert_eq!(reference.dimensions(), (12, 10));
            sender.send(DirectEvent::Completed(vec![result("Remixed", 0)])).unwrap();
        });
        let original = app.session.active().unwrap().doc.layers[0].clone();
        start(&mut app, "remix").unwrap();
        app.run("select.rect", json!({"x":30,"y":20,"width":2,"height":3})).unwrap();
        let history = app.session.active().unwrap().history.past_len();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        let state = app.session.active().unwrap();
        assert_eq!(state.doc.layers.len(), 2);
        assert_eq!(state.doc.layers[0], original);
        assert_eq!(state.doc.layers[1].surface().unwrap().content_bounds(), Rect::new(5, 7, 17, 17));
        assert_eq!(state.doc.selection.as_ref().unwrap().content_bounds(), Rect::new(30, 20, 32, 23));
        assert_eq!(state.history.past_len(), history + 1);
        app.run("edit.undo", json!({})).unwrap();
        assert_eq!(app.session.active().unwrap().doc.layers.len(), 1);
    }

    #[test]
    fn direct_reference_echo_keeps_odd_offset_pixels_and_original_irregular_coverage() {
        let mut app = app(|request, sender| {
            assert_eq!(request.input_size, [17, 11]);
            sender
                .send(DirectEvent::Completed(vec![DirectImage {
                    bytes: request.reference.unwrap(),
                    name: "Exact reference echo".into(),
                    ..Default::default()
                }]))
                .unwrap();
        });
        let area = Rect::new(9, 13, 26, 24);
        app.session
            .edit("Pattern and fractional selection", |doc, _| {
                let mut surface = Surface::new(doc.pixel_format());
                let mut pixels = Vec::new();
                for y in 0..30 {
                    for x in 0..40 {
                        pixels.extend([x as f32 / 39.0, y as f32 / 29.0, (x + y) as f32 / 68.0, 1.0]);
                    }
                }
                surface.try_write_region(Rect::new(0, 0, 40, 30), &pixels).unwrap();
                doc.layers[0].content = photocraft_doc::LayerContent::Raster(surface);
                let mut selection =
                    Surface::new(photocraft_color::PixelFormat::new(photocraft_color::ColorMode::Grayscale, photocraft_color::SampleType::U16, false));
                selection.fill_rect(area, &[1.0]);
                selection.fill_rect(Rect::new(14, 16, 16, 18), &[0.0]);
                selection.fill_rect(Rect::new(9, 13, 10, 24), &[0.25]);
                doc.selection = Some(selection);
                Ok(())
            })
            .unwrap();
        let source = app.session.active().unwrap().doc.layers[0].clone();
        let coverage = app.session.active().unwrap().doc.selection.clone().unwrap();
        start(&mut app, "remix").unwrap();
        app.run("select.rect", json!({"x":30,"y":1,"width":3,"height":3})).unwrap();
        let history = app.session.active().unwrap().history.past_len();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        let state = app.session.active().unwrap();
        let placed = state.doc.layers[1].surface().unwrap();
        assert_eq!(placed.content_bounds(), area);
        assert_eq!(state.doc.layers[0], source);
        assert_eq!(state.doc.selection.as_ref().unwrap().content_bounds(), Rect::new(30, 1, 33, 4));
        for y in area.y0..area.y1 {
            for x in area.x0..area.x1 {
                let pixel = placed.rgba(x, y);
                let expected = source.surface().unwrap().rgba(x, y);
                let alpha = coverage.rgba(x, y)[0];
                assert!((pixel[3] - alpha).abs() < 0.005, "original selection alpha at ({x},{y})");
                if alpha > 0.0 {
                    for channel in 0..3 {
                        assert!((pixel[channel] - expected[channel]).abs() < 0.005, "reference pixel shifted at ({x},{y}), channel {channel}");
                    }
                }
            }
        }
        assert_eq!(state.history.past_len(), history + 1);
        app.run("edit.undo", json!({})).unwrap();
        assert_eq!(app.session.active().unwrap().doc.layers.len(), 1);
    }

    #[test]
    fn direct_png_jpeg_webp_results_fill_saved_selection_or_explicit_canvas_without_offsets() {
        for (width, height, format) in [(3, 7, Format::Png), (53, 29, Format::Jpeg), (17, 11, Format::WebP)] {
            let mut pixels = Vec::new();
            for y in 0..height {
                for x in 0..width {
                    pixels.extend(match (x < width / 2, y < height / 2) {
                        (true, true) => [255, 0, 0],
                        (false, true) => [0, 255, 0],
                        (true, false) => [0, 0, 255],
                        (false, false) => [255, 255, 0],
                    });
                }
            }
            let image = Image::from_u8(width, height, ChannelLayout::Rgb, pixels).unwrap();
            let bytes = photocraft_codecs::encode(&image, format, &Default::default()).unwrap();
            for (new_canvas, grow) in [(false, false), (false, true), (true, false)] {
                let bytes = bytes.clone();
                let mut app = app(move |_, sender| {
                    sender.send(DirectEvent::Completed(vec![DirectImage { bytes: bytes.clone(), name: "Aspect check".into(), ..Default::default() }])).unwrap();
                });
                app.ui.yorus_ai.new_canvas = new_canvas;
                app.ui.yorus_ai.grow_document = grow;
                app.ui.yorus_ai.width = 31;
                app.ui.yorus_ai.height = 19;
                let source = app.session.active().unwrap().doc.clone();
                start(&mut app, "remix").unwrap();
                poll(&mut app, &egui::Context::default());
                assert!(!app.ui.yorus_ai.error, "{format:?}: {}", app.ui.yorus_ai.status);
                let document = &app.session.active().unwrap().doc;
                // A result with more pixels than the 12 x 10 selection grows the whole 40 x 30
                // canvas by one factor; the selection keeps its place relative to the canvas.
                let k = f64::from(document.size.width) / 40.0;
                let grows = grow && (width > 12 || height > 10);
                assert_eq!(k > 1.0, grows, "{format:?}, grow={grow}");
                let scaled = |v: i32| (f64::from(v) * k).round() as i32;
                let area = if new_canvas { Rect::new(0, 0, 31, 19) } else { Rect::new(scaled(5), scaled(7), scaled(17), scaled(17)) };
                let surface = document.layers.last().unwrap().surface().unwrap();
                let bounds = surface.content_bounds();
                for (got, want) in [(bounds.x0, area.x0), (bounds.y0, area.y0), (bounds.x1, area.x1), (bounds.y1, area.y1)] {
                    assert!((got - want).abs() <= 1, "{format:?}, canvas={new_canvas}, grow={grow}: {bounds:?} vs {area:?}");
                }
                if grows {
                    assert!(bounds.width() >= width && bounds.height() >= height, "every generated pixel is kept");
                }
                let area = bounds;
                for (x, y, color) in [
                    (area.x0, area.y0, [1.0, 0.0, 0.0]),
                    (area.x1 - 1, area.y0, [0.0, 1.0, 0.0]),
                    (area.x0, area.y1 - 1, [0.0, 0.0, 1.0]),
                    (area.x1 - 1, area.y1 - 1, [1.0, 1.0, 0.0]),
                ] {
                    let pixel = surface.rgba(x, y);
                    assert!(pixel[3] > 0.99);
                    for channel in 0..3 {
                        assert!((pixel[channel] - color[channel]).abs() < 0.15, "{format:?} image corner shifted at ({x},{y})");
                    }
                }
                if new_canvas {
                    assert_eq!(app.session.documents().len(), 2);
                    assert_eq!(app.session.documents()[0].doc, source);
                    assert_eq!((document.size.width, document.size.height), (31, 19));
                } else if !grows {
                    assert_eq!(document.layers[0], source.layers[0]);
                } else {
                    assert_eq!(document.layers.len(), source.layers.len() + 1, "the base layer is resampled, not replaced");
                }
            }
        }
    }

    #[test]
    fn tab_switch_places_into_source_and_restores_current_tab() {
        let mut app = ready_app();
        start(&mut app, "remix").unwrap();
        app.run("file.new", json!({"width":20,"height":20})).unwrap();
        let visible = app.session.active().unwrap().doc.id;
        poll(&mut app, &egui::Context::default());
        assert_eq!(app.session.active().unwrap().doc.id, visible);
        assert_eq!(app.session.documents()[0].doc.layers.len(), 2);
        assert_eq!(app.session.active().unwrap().doc.layers.len(), 1);
    }

    #[test]
    fn fresh_canvas_uses_only_explicit_references_and_exact_dimensions() {
        let mut app = app(|request, sender| {
            assert!(request.reference.is_none());
            assert_eq!(request.references.len(), 1);
            assert_eq!(request.input_size, [128, 96]);
            sender.send(DirectEvent::Completed(vec![result("Fresh image", 0)])).unwrap();
        });
        add_reference(&mut app, "style.png".into(), png([100, 50, 80, 255])).unwrap();
        app.ui.yorus_ai.new_canvas = true;
        app.ui.yorus_ai.width = 128;
        app.ui.yorus_ai.height = 96;
        let original = app.session.active().unwrap().doc.clone();
        start(&mut app, "remix").unwrap();
        poll(&mut app, &egui::Context::default());
        assert_eq!(app.session.documents().len(), 2);
        assert_eq!(app.session.documents()[0].doc, original);
        let document = &app.session.active().unwrap().doc;
        assert_eq!((document.size.width, document.size.height), (128, 96));
    }

    #[test]
    fn crystal_can_open_exact_upscaled_canvas_with_selection_reference() {
        let mut app = app(|request, sender| {
            assert_eq!(request.operation, "upscale");
            assert_eq!(request.model, "crystal-upscaler");
            assert_eq!(request.scale_factor, 3);
            assert_eq!(request.input_size, [12, 10]);
            assert!(request.reference.is_some());
            sender.send(DirectEvent::Completed(vec![result("Upscaled", 0)])).unwrap();
        });
        app.ui.yorus_ai.upscale_new_canvas = true;
        app.ui.yorus_ai.scale_factor = 3;
        start(&mut app, "upscale").unwrap();
        poll(&mut app, &egui::Context::default());
        let document = &app.session.active().unwrap().doc;
        assert_eq!((document.size.width, document.size.height), (36, 30));
    }

    #[test]
    fn decomposition_respects_selection_mask_and_ascending_layer_order() {
        let mut app = app(|request, sender| {
            assert_eq!(request.operation, "layers");
            assert_eq!(request.input_size, [12, 10]);
            assert!(request.mask.is_none(), "only Ideogram uses the provider edit mask");
            sender.send(DirectEvent::Completed(vec![result("Foreground", 8), result("Base", 0), result("Middle", 4)])).unwrap();
        });
        app.session
            .edit("Nonrectangular selection", |doc, _| {
                let mut mask = Surface::new(photocraft_color::PixelFormat::GRAY8);
                mask.fill_rect(Rect::new(5, 7, 17, 17), &[1.0]);
                mask.fill_rect(Rect::new(8, 9, 10, 11), &[0.0]);
                doc.selection = Some(mask);
                Ok(())
            })
            .unwrap();
        start(&mut app, "layers").unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        let doc = &app.session.active().unwrap().doc;
        assert_eq!(doc.layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), vec!["Background", "Base", "Middle", "Foreground"]);
        for layer in doc.layers.iter().skip(1) {
            let surface = layer.surface().unwrap();
            assert_eq!(surface.content_bounds(), Rect::new(5, 7, 17, 17));
            assert!(surface.rgba(9, 10)[3] < 0.001);
            assert!(surface.rgba(6, 8)[3] > 0.99);
            assert!(surface.rgba(18, 18)[3] < 0.001);
        }
    }

    #[test]
    fn decomposition_without_selection_captures_visible_canvas() {
        let mut app = app(|request, sender| {
            assert_eq!(request.input_size, [40, 30]);
            sender.send(DirectEvent::Completed(vec![result("Separated base", 0)])).unwrap();
        });
        app.run("select.deselect", json!({})).unwrap();
        start(&mut app, "layers").unwrap();
        poll(&mut app, &egui::Context::default());
        let doc = &app.session.active().unwrap().doc;
        assert_eq!(doc.layers[1].surface().unwrap().content_bounds(), Rect::new(0, 0, 40, 30));
    }

    #[test]
    fn ideogram_receives_black_edit_white_preserve_mask() {
        let mut app = app(|request, sender| {
            assert_eq!(request.quality, "very_low");
            let image = decode_image(request.mask.as_ref().unwrap()).unwrap();
            assert_eq!(image.dimensions(), (12, 10));
            assert!(image.get(0, 0, 0) < 0.001);
            assert!(image.get(4, 3, 0) > 0.999);
            sender.send(DirectEvent::Completed(vec![result("Precise edit", 0)])).unwrap();
        });
        app.session
            .edit("Selection hole", |doc, _| {
                let mut mask = Surface::new(photocraft_color::PixelFormat::GRAY8);
                mask.fill_rect(Rect::new(5, 7, 17, 17), &[1.0]);
                mask.fill_rect(Rect::new(8, 9, 11, 12), &[0.0]);
                doc.selection = Some(mask);
                Ok(())
            })
            .unwrap();
        handle(&mut app, "yorusai.remix", &json!({"model":"ideogram-4-5-precise-edit","quality":"very_low"})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
    }

    #[test]
    fn resized_source_retains_every_result_and_prevents_replacement() {
        let mut app = app(|_, sender| sender.send(DirectEvent::Completed(vec![result("Base", 0), result("Object", 1)])).unwrap());
        start(&mut app, "layers").unwrap();
        app.run("image.canvasSize", json!({"width":50,"height":40})).unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(app.ui.yorus_ai.error);
        assert_eq!(app.yorus_ai_runtime.pending.len(), 2);
        assert!(start(&mut app, "remix").is_err());
        app.run("edit.undo", json!({})).unwrap();
        place_pending(&mut app);
        assert!(app.yorus_ai_runtime.pending.is_empty());
        assert_eq!(app.session.active().unwrap().doc.layers.len(), 3);
    }

    #[test]
    fn cancellation_discards_late_provider_result() {
        let mut app = ready_app();
        start(&mut app, "remix").unwrap();
        handle(&mut app, "yorusai.cancel", &json!({})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert_eq!(app.session.active().unwrap().doc.layers.len(), 1);
        assert!(app.yorus_ai_runtime.pending.is_empty());
        assert!(!app.yorus_ai_runtime.busy());
    }

    #[test]
    fn invalid_input_and_missing_keys_never_start_provider() {
        let mut app = app(|_, _| panic!("must not call provider"));
        for params in [json!([]), json!({"model":"unknown"}), json!({"scaleFactor":99}), json!({"ratio":"0:0"}), json!({"quality":"fake"}), json!({"width":-1})]
        {
            assert!(handle(&mut app, "yorusai.run", &params).unwrap().is_err());
        }
        app.run("select.deselect", json!({})).unwrap();
        assert!(start(&mut app, "remix").is_err());
        app.yorus_ai_runtime.keys = DirectKeys::default();
        assert!(start(&mut app, "layers").is_err());
        app.ui.yorus_ai.new_canvas = true;
        app.ui.yorus_ai.width = u32::MAX;
        assert!(start(&mut app, "remix").is_err());
        assert!(!app.yorus_ai_runtime.busy());
    }

    #[test]
    fn references_are_bounded_and_keys_and_images_never_serialize_in_ui_state() {
        let mut app = ready_app();
        let bytes = png([40, 90, 160, 255]);
        for _ in 0..MAX_REFS {
            add_reference(&mut app, "C:\\private\\style.png".into(), bytes.clone()).unwrap();
        }
        assert!(add_reference(&mut app, "extra.png".into(), bytes).is_err());
        assert_eq!(app.yorus_ai_runtime.references[0].name, "style.png");
        app.yorus_ai_runtime.key_input = "test-secret-never-persist".into();
        let saved = serde_json::to_string(&app.ui).unwrap();
        assert!(!saved.contains("test-secret-never-persist"));
        assert!(!saved.contains("style.png"));
        assert!(!saved.contains("iVBOR"));
        let inspected = handle(&mut app, "yorusai.inspect", &json!({})).unwrap().unwrap().to_string();
        assert!(!inspected.contains("test-secret-never-persist"));
        handle(&mut app, "yorusai.open", &json!({})).unwrap().unwrap();
        assert_eq!(app.ui.ai_sidebar.tab, crate::ai_sidebar::Tab::YorusAi);
    }

    #[test]
    fn option_matrices_and_prompt_builder_preserve_plugin_contract() {
        let keys = DirectKeys { replicate: true, byteplus: true, google: true };
        assert_eq!(provider("seedream-5.5", keys), "byteplus");
        assert_eq!(provider("seedream-5.5", DirectKeys { byteplus: false, ..keys }), "replicate", "Replicate hosts Seedream 5.0 Pro");
        assert_eq!(provider("seedream-5.5", DirectKeys::default()), "byteplus", "with no key, ask for the BytePlus one");
        assert_eq!(resolutions("seedream-5.5"), &["1K", "1.5K", "2K"]);
        assert!(!ratios("seedream-5.5").contains(&"5:4"));
        let state = State { model: "nano-banana-2.1".into(), resolution: "4K".into(), ratio: "16:9".into(), ..Default::default() };
        let [width, height] = preset_size(&state);
        assert!(width > height && width >= 3840, "{width}x{height}");
        let builder = PromptBuilder { style_reference: true, ..Default::default() };
        let prompt = make_prompt(&builder);
        assert!(prompt.contains("IMAGE B"));
        assert!(prompt.contains("Do not copy its design"));
        assert!(prompt.contains("Preserve the exact composition"));
    }

    #[test]
    fn retired_models_migrate_and_seedream_auto_keeps_the_captured_or_canvas_shape() {
        let mut old_gpt = State { model: "gpt-image-2".into(), ..Default::default() };
        normalize(&mut old_gpt);
        assert_eq!(old_gpt.model, "nano-banana-2.1", "the removed OpenAI API model falls back to the default");
        let mut old_seedream = State { model: "seedream-5-pro".into(), ratio: "3:2".into(), resolution: "2K".into(), ..Default::default() };
        normalize(&mut old_seedream);
        assert_eq!((old_seedream.model.as_str(), old_seedream.ratio.as_str(), old_seedream.resolution.as_str()), ("seedream-5.5", "3:2", "2K"));
        let mut saved = State { model: "seedream-5.5".into(), ratio: "3:2".into(), resolution: "1.5K".into(), background: "transparent".into(), ..Default::default() };
        let before = saved.clone();
        normalize(&mut saved);
        assert_eq!(saved, before, "existing valid explicit settings remain unchanged");
        for new_canvas in [false, true] {
            let mut app = app(move |request, sender| {
                assert_eq!(request.model, "seedream-5.5");
                assert_eq!(request.background, "transparent");
                assert_eq!(request.ratio, "auto");
                assert_eq!(request.input_size, if new_canvas { [31, 19] } else { [11, 17] });
                assert_eq!(request.reference.is_none(), new_canvas);
                sender.send(DirectEvent::Completed(vec![result("Auto frame", 0)])).unwrap();
            });
            app.run("select.rect", json!({"x":9,"y":5,"width":11,"height":17})).unwrap();
            handle(
                &mut app,
                "yorusai.remix",
                &json!({"model":"seedream-5.5","ratio":"auto","background":"transparent","mode":if new_canvas {"canvas"} else {"selection"},"width":31,"height":19}),
            )
            .unwrap()
            .unwrap();
            assert_eq!(preset_size(&app.ui.yorus_ai), [31, 19], "Auto must retain explicit new-canvas dimensions");
            poll(&mut app, &egui::Context::default());
            assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
            let bounds = app.session.active().unwrap().doc.layers.last().unwrap().surface().unwrap().content_bounds();
            assert_eq!(bounds, if new_canvas { Rect::new(0, 0, 31, 19) } else { Rect::new(9, 5, 20, 22) });
        }
    }

    #[test]
    fn layer_and_upscale_config_do_not_inherit_incompatible_remix_settings() {
        let mut app = app(|request, sender| {
            assert_eq!(request.operation, "layers");
            assert_eq!(request.model, "seedream-5.5");
            assert_eq!(request.resolution, "2K");
            assert_eq!(request.prompt, "Separate the plants");
            assert_eq!((request.max_layers, request.text_layers), (30, true));
            sender.send(DirectEvent::Completed(vec![result("Plants", 0)])).unwrap();
        });
        app.ui.yorus_ai.model = "flux-3".into();
        app.ui.yorus_ai.resolution = "1k".into();
        handle(&mut app, "yorusai.layers", &json!({"prompt":"Separate the plants","resolution":"2K","maxLayers":30,"textLayers":true})).unwrap().unwrap();
        assert!(configure(&mut app, &json!({"maxLayers":101}), "layers").is_err());
        assert_eq!(app.ui.yorus_ai.model, "flux-3");
        assert_eq!(app.ui.yorus_ai.resolution, "1k");
        assert_eq!(app.ui.yorus_ai.prompt, "Restyle the selected image");
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error);
        app.ui.yorus_ai.model = "ideogram-4-5-precise-edit".into();
        configure(&mut app, &json!({"mode":"canvas","scaleFactor":2}), "upscale").unwrap();
        assert!(app.ui.yorus_ai.upscale_new_canvas);
        configure(&mut app, &json!({"model":"nano-banana-2.1","fit":"exact"}), "remix").unwrap();
        assert!(!app.ui.yorus_ai.grow_document);
        configure(&mut app, &json!({"fit":"grow"}), "remix").unwrap();
        assert!(app.ui.yorus_ai.grow_document);
        assert!(configure(&mut app, &json!({"fit":"stretch"}), "remix").is_err());
        assert!(app.ui.yorus_ai.grow_document, "a refused request changes nothing");
    }

    #[test]
    fn native_key_callbacks_only_return_presence_and_clear_typed_secret() {
        let mut app = ready_app();
        app.services.yorus_ai_save_key = Some(Box::new(|provider, key, sender| {
            assert_eq!(provider, "byteplus");
            assert_eq!(key, "test-dummy-key");
            sender.send(Ok(DirectKeys { byteplus: true, ..Default::default() })).unwrap();
        }));
        app.yorus_ai_runtime.key_provider = "byteplus".into();
        app.yorus_ai_runtime.key_input = "test-dummy-key".into();
        save_key(&mut app, false).unwrap();
        assert!(app.yorus_ai_runtime.key_input.is_empty());
        poll(&mut app, &egui::Context::default());
        assert!(app.yorus_ai_runtime.keys.byteplus);
        app.yorus_ai_runtime.key_provider = "openai".into();
        assert!(save_key(&mut app, false).is_err(), "OpenAI API keys are no longer accepted");
        assert!(!app.yorus_ai_runtime.inspect().to_string().contains("test-dummy-key"));
        assert_eq!(app.ui.yorus_ai.status, "Provider keys updated.");
    }

    /// A red picture with a layer of green marks above it at (9, 9)-(11, 15): inside the test
    /// selection at (5, 7), so (4..6, 2..8) in a capture.
    fn add_marks(app: &mut PhotocraftApp) -> photocraft_doc::LayerId {
        app.session
            .edit("Draw marks", |doc, active| {
                let bounds = doc.bounds();
                doc.layer_mut(active.unwrap()).unwrap().surface_mut().unwrap().fill_rect(bounds, &[1.0, 0.0, 0.0, 1.0]);
                let mut marks = photocraft_doc::Layer::raster("Marks", doc.pixel_format());
                marks.surface_mut().unwrap().fill_rect(Rect::new(9, 9, 11, 15), &[0.0, 1.0, 0.0, 1.0]);
                Ok(doc.insert_above(*active, marks))
            })
            .unwrap()
    }

    /// Whether `bytes`' pixel at `[x, y]` is a green mark (true) or the red picture (false).
    fn marked(bytes: &[u8], [x, y]: [u32; 2]) -> bool {
        let image = decode_image(bytes).unwrap();
        let (red, green) = (image.get(x, y, 0), image.get(x, y, 1));
        assert!((red > 0.99 && green < 0.01) || (red < 0.01 && green > 0.99), "{red} {green}");
        green > 0.99
    }

    #[test]
    fn guide_marks_go_right_after_the_clean_picture_with_a_prompt_that_explains_them() {
        let (sent, requests) = mpsc::channel();
        let mut app = app(move |request, sender| {
            sent.send(request).unwrap();
            sender.send(DirectEvent::Completed(vec![result("Guided", 0)])).unwrap();
        });
        let marks = add_marks(&mut app);
        app.ui.yorus_ai.model = NB3.into();
        app.ui.yorus_ai.prompt = "  Plant a palm tree on each mark. ".into();
        configure(&mut app, &json!({"guide": marks.0}), "remix").unwrap();
        assert_eq!(app.yorus_ai_runtime.inspect()["guide"], json!(marks.0));
        add_reference(&mut app, "Palm".into(), png([0, 0, 255, 255])).unwrap();
        start(&mut app, "remix").unwrap();
        let request = requests.recv().unwrap();
        // The document's (10, 12), on the marks, is (5, 5) in a capture of the selection at (5, 7).
        assert!(!marked(request.reference.as_ref().unwrap(), [5, 5]), "the picture to edit goes without the marks");
        assert_eq!(request.references.len(), 2, "the guide, then the panel's own reference");
        assert!(marked(&request.references[0], [5, 5]), "the guide shows them");
        assert_eq!(decode_image(&request.references[1]).unwrap().dimensions(), (3, 2));
        assert!(request.prompt.starts_with("Image 1 is the picture to edit. Image 2 is the same picture with the user's guide marks"), "{}", request.prompt);
        assert!(request.prompt.contains("lighting: Plant a palm tree on each mark.\nReturn image 1"), "{}", request.prompt);
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        let doc = &app.session.active().unwrap().doc;
        assert!(doc.layer(marks).is_some_and(|layer| layer.visible), "the marks layer is left as it was");
        assert_eq!(doc.layers.len(), 3);
        assert_eq!((doc.layers[1].id, doc.layers[2].name.as_str()), (marks, "Guided"), "the result goes above the marks it covers");
        app.run("edit.undo", json!({})).unwrap();
        // Without a guide nothing changes: the picture keeps the marks and the prompt is the user's.
        configure(&mut app, &json!({"guide": null}), "remix").unwrap();
        start(&mut app, "remix").unwrap();
        let plain = requests.recv().unwrap();
        assert!(marked(plain.reference.as_ref().unwrap(), [5, 5]));
        assert_eq!((plain.references.len(), plain.prompt.as_str()), (1, "  Plant a palm tree on each mark. "));
    }

    #[test]
    fn a_hard_mask_edit_names_the_guide_after_the_mask_and_hidden_marks_are_refused() {
        let (sent, requests) = mpsc::channel();
        let mut app = app(move |request, sender| {
            sent.send(request).unwrap();
            sender.send(DirectEvent::Completed(vec![result("Guided", 0)])).unwrap();
        });
        let marks = add_marks(&mut app);
        configure(&mut app, &json!({"model": NB3, "hardMask": true, "guide": marks.0}), "remix").unwrap();
        start(&mut app, "remix").unwrap();
        let request = requests.recv().unwrap();
        assert!(request.mask.is_some() && request.google.hard_mask);
        assert!(request.prompt.starts_with("Image 1 is the picture to edit. Image 3 is"), "{}", request.prompt);
        // The hard mask's margin widens the capture by a quarter on each side, to (2, 4): the
        // document's (10, 12) is (8, 8) there.
        assert!(!marked(request.reference.as_ref().unwrap(), [8, 8]) && marked(&request.references[0], [8, 8]));
        poll(&mut app, &egui::Context::default());
        app.session
            .edit("Hide marks", |doc, _| {
                doc.layer_mut(marks).unwrap().visible = false;
                Ok(())
            })
            .unwrap();
        assert!(start(&mut app, "remix").unwrap_err().contains("Show the guide marks layer"));
        assert!(requests.try_recv().is_err(), "nothing was sent");
    }

    #[test]
    fn the_guide_choice_is_checked_cleared_and_dropped_with_its_layer() {
        let mut app = ready_app();
        let marks = add_marks(&mut app);
        for (params, operation) in [
            (json!({"guide": 999_999}), "remix"),
            (json!({"guide": "Marks"}), "remix"),
            (json!({"guide": marks.0, "mode": "canvas"}), "remix"),
            (json!({"guide": marks.0, "model": "ideogram-4-5-precise-edit"}), "remix"),
            (json!({"guide": marks.0, "model": NB3, "output": "animation"}), "remix"),
            (json!({"guide": marks.0}), "upscale"),
        ] {
            let settings = app.ui.yorus_ai.clone();
            assert!(configure(&mut app, &params, operation).is_err(), "{params}");
            assert_eq!((app.yorus_ai_runtime.guide, &app.ui.yorus_ai), (None, &settings), "a refused call changes nothing: {params}");
        }
        configure(&mut app, &json!({"guide": marks.0}), "remix").unwrap();
        assert_eq!(guide_layer(&app), Some(marks));
        configure(&mut app, &json!({"prompt": "Other words"}), "remix").unwrap();
        assert_eq!(guide_layer(&app), Some(marks), "kept until changed");
        app.ui.yorus_ai.new_canvas = true;
        assert_eq!(guide_layer(&app), None, "a new canvas has no picture to mark");
        app.ui.yorus_ai.new_canvas = false;
        for index in 0..MAX_REFS {
            add_reference(&mut app, format!("Reference {index}"), png([0, 0, 255, 255])).unwrap();
        }
        assert!(start(&mut app, "remix").unwrap_err().contains("reference places"));
        app.yorus_ai_runtime.references.clear();
        app.session
            .edit("Delete marks", |doc, _| {
                doc.layers.retain(|layer| layer.id != marks);
                Ok(())
            })
            .unwrap();
        assert_eq!(guide_layer(&app), None, "a deleted layer guides nothing");
        app.run("file.new", json!({"width": 40, "height": 30})).unwrap();
        let other = add_marks(&mut app);
        app.yorus_ai_runtime.guide = Some((app.session.active().unwrap().doc.id.0.wrapping_add(1), other.0));
        assert_eq!(guide_layer(&app), None, "a choice made for another document");
    }

    #[test]
    fn narrow_native_panel_renders_each_tool_and_key_controls_without_overflow() {
        for theme in [crate::theme::ThemeKind::StudioLight, crate::theme::ThemeKind::Studio] {
            for tab in ["remix", "google", "guide", "upscale", "layers", "extract", "keys"] {
                let mut app = app(|_, _| panic!("rendering must not start a provider request"));
                app.ui.yorus_ai.tab = if ["google", "guide"].contains(&tab) { "remix".into() } else { tab.into() };
                if tab == "guide" {
                    // A chosen guide layer with a long name, nested in a group.
                    let marks = add_marks(&mut app);
                    app.session
                        .edit("Group marks", |doc, _| {
                            let layer = doc.layer_mut(marks).unwrap();
                            layer.name = "Marks for the palm trees along the lagoon and the beach, drawn in bright green".into();
                            let index = doc.layers.iter().position(|layer| layer.id == marks).unwrap();
                            let inner = doc.layers.remove(index);
                            doc.layers.push(photocraft_doc::Layer::group("Guides", vec![inner]));
                            Ok(())
                        })
                        .unwrap();
                    configure(&mut app, &json!({"guide": marks.0}), "remix").unwrap();
                }
                if tab == "google" {
                    // Every Google control at once: an animation, the hard mask and model notes.
                    app.ui.yorus_ai.model = NB3.into();
                    app.ui.yorus_ai.google_output = "animation".into();
                    app.ui.yorus_ai.google_mask = true;
                    app.ui.yorus_ai.google_keep = true;
                    app.yorus_ai_runtime.last_interaction = "v1_render".into();
                    app.yorus_ai_runtime.notes = "A long note from the model with a source: https://example.com/a-very-long-address-that-must-wrap".into();
                    app.ui.yorus_ai.upscale_engine = NB3.into();
                    app.ui.yorus_ai.layer_engine = NB3.into();
                }
                app.yorus_ai_runtime.show_keys = tab == "keys";
                let ctx = egui::Context::default();
                PhotocraftApp::setup_context(&ctx, theme);
                let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(280.0, 620.0));
                let mut content = egui::Rect::NOTHING;
                let mut output = ctx.run_ui(egui::RawInput { screen_rect: Some(rect), ..Default::default() }, |ui| {
                    panel(&mut app, ui);
                    content = ui.min_rect();
                });
                // This is a geometry-only frame; no renderer consumes its font atlas uploads.
                output.textures_delta.clear();
                assert!(!output.shapes.is_empty());
                assert!(content.right() <= rect.right() + 1.0, "{theme:?}/{tab}: {content:?}");
            }
        }
    }

    #[test]
    fn live_command_specs_include_parameters_and_current_document_requirements() {
        let mut app = ready_app();
        let specs = command_specs(&app);
        assert_eq!(specs.len(), 7);
        for id in ["yorusai.run", "yorusai.remix", "yorusai.upscale", "yorusai.layers", "yorusai.extract", "yorusai.inspect", "yorusai.cancel"] {
            let matching: Vec<_> = specs.iter().filter(|s| s["id"] == id).collect();
            assert_eq!(matching.len(), 1, "{id}");
            let spec = matching[0];
            assert!(spec["enabled"].as_bool().unwrap());
            assert!(spec["disabledReason"].is_null());
            assert!(spec["menu"].as_array().unwrap().is_empty());
            assert!(spec["shortcut"].is_null());
            assert_eq!(spec["needsDocument"], false);
            let params = spec["params"].as_str().unwrap();
            assert!(!params.is_empty());
            if id == "yorusai.remix" {
                assert!(params.contains("nano-banana-2.1") && params.contains("mode") && params.contains("width") && params.contains("quality"));
            }
            if id == "yorusai.upscale" {
                assert!(params.contains("scaleFactor") && params.contains("2..8"));
            }
            if id == "yorusai.layers" {
                assert!(params.contains("prompt") && params.contains("resolution") && params.contains("BytePlus") && params.contains("maxLayers"));
            }
            if id == "yorusai.remix" {
                assert!(!params.contains("gpt-image") && params.contains("seedream-5.5") && params.contains("background"));
            }
        }
        app.session = photocraft_engine::Session::new();
        let specs = command_specs(&app);
        assert_eq!(specs.iter().find(|s| s["id"] == "yorusai.layers").unwrap()["needsDocument"], true);
        app.ui.yorus_ai.new_canvas = true;
        let specs = command_specs(&app);
        let remix = specs.iter().find(|s| s["id"] == "yorusai.remix").unwrap();
        assert_eq!(remix["needsDocument"], false);
        assert_eq!(remix["enabled"], true);
    }

    #[test]
    fn codex_turn_can_inspect_metadata_but_cannot_recursively_launch_direct_generation() {
        let mut app = ready_app();
        app.services.codex_chat = Some(Box::new(|_, _, _| {}));
        app.ui.codex.chat_prompt = "Inspect the canvas".into();
        crate::codex_ui::send_chat(&mut app).unwrap();
        assert!(app.codex_runtime.busy());
        let specs = command_specs(&app);
        for spec in &specs {
            let query = spec["id"] == "yorusai.inspect" || spec["id"] == "yorusai.cancel";
            assert_eq!(spec["enabled"], query);
        }
        assert!(handle(&mut app, "yorusai.inspect", &json!({})).unwrap().is_ok());
        assert!(handle(&mut app, "yorusai.run", &json!({"operation":"remix"})).unwrap().is_err());
        assert!(!app.yorus_ai_runtime.busy());
        assert_eq!(app.session.active().unwrap().doc.layers.len(), 1);
    }

    /// A PNG of `width` x `height` whose quadrants are red, green, blue and yellow: a 2 x 2 sheet.
    fn quadrants(width: u32, height: u32) -> Vec<u8> {
        let mut pixels = Vec::new();
        for y in 0..height {
            for x in 0..width {
                pixels.extend(match (x < width / 2, y < height / 2) {
                    (true, true) => [255, 0, 0],
                    (false, true) => [0, 255, 0],
                    (true, false) => [0, 0, 255],
                    (false, false) => [255, 255, 0],
                });
            }
        }
        let image = Image::from_u8(width, height, ChannelLayout::Rgb, pixels).unwrap();
        photocraft_codecs::encode(&image, Format::Png, &Default::default()).unwrap()
    }

    #[test]
    fn google_remix_sends_its_options_and_continues_only_the_last_kept_remix() {
        struct Seen {
            operation: String,
            model: String,
            resolution: String,
            ratio: String,
            background: String,
            google: GoogleOptions,
        }
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Seen>::new()));
        let log = seen.clone();
        let mut app = app(move |request, sender| {
            let mut log = log.lock().unwrap();
            // Like Google AI Studio: an interaction id only for a kept request.
            let id = if request.google.keep_history { format!("v1_{}", log.len() + 1) } else { String::new() };
            log.push(Seen {
                operation: request.operation,
                model: request.model,
                resolution: request.resolution,
                ratio: request.ratio,
                background: request.background,
                google: request.google,
            });
            sender.send(DirectEvent::Interaction { id, text: "Drawn as asked.\n\nSources:\nhttps://example.com/reference".into() }).unwrap();
            sender.send(DirectEvent::Completed(vec![result("Google result", 0)])).unwrap();
        });
        let first = json!({"model":"nano-banana-3","prompt":"Paint it as a watercolour","resolution":"4K","ratio":"21:9","background":"transparent",
            "thinking":"high","search":"web_image","png":true,"keep":true,"videoUrl":" https://www.youtube.com/watch?v=abc123 "});
        handle(&mut app, "yorusai.remix", &first).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        assert_eq!(app.yorus_ai_runtime.last_interaction, "v1_1");
        assert!(app.yorus_ai_runtime.notes.contains("https://example.com/reference"));
        assert_eq!(app.yorus_ai_runtime.inspect()["canContinue"], true);
        handle(&mut app, "yorusai.remix", &json!({"prompt":"Now at night","continue":true})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert_eq!(app.yorus_ai_runtime.last_interaction, "v1_2");
        handle(&mut app, "yorusai.extract", &json!({"kind":"normals"})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        assert_eq!(app.yorus_ai_runtime.last_interaction, "v1_2", "only a remix can be continued");
        handle(&mut app, "yorusai.remix", &json!({"model":"google-nano-banana-2","prompt":"Fresh start","keep":false})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        assert_eq!(app.yorus_ai_runtime.inspect()["canContinue"], false, "a remix that was not kept ends the chain");
        let persisted = serde_json::to_string(&app.ui).unwrap();
        assert!(!persisted.contains("example.com") && !persisted.contains("v1_"), "notes and interaction ids are runtime only");

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 4);
        let first = &seen[0];
        assert_eq!(
            (first.operation.as_str(), first.model.as_str(), first.resolution.as_str(), first.ratio.as_str(), first.background.as_str()),
            ("remix", NB3, "4K", "21:9", "transparent")
        );
        assert_eq!((first.google.thinking.as_str(), first.google.search.as_str()), ("high", "web_image"));
        assert!(first.google.png && first.google.keep_history && !first.google.hard_mask && !first.google.svg);
        assert_eq!(first.google.video_url, "https://www.youtube.com/watch?v=abc123");
        assert_eq!((first.google.previous_interaction.as_str(), first.google.animation_frames), ("", 0));
        assert_eq!(seen[1].google.previous_interaction, "v1_1");
        let extract = &seen[2];
        assert_eq!((extract.operation.as_str(), extract.model.as_str(), extract.resolution.as_str()), ("extract", NB3, "2K"));
        assert_eq!(extract.google.extract, "normals");
        assert_eq!((extract.google.search.as_str(), extract.google.video_url.as_str(), extract.google.previous_interaction.as_str()), ("off", "", ""));
        assert!(!extract.google.keep_history, "only remixes are kept at Google");
        let unkept = &seen[3];
        assert_eq!(unkept.model, "google-nano-banana-2");
        assert_eq!(unkept.background, "auto", "only Nano Banana 3 draws transparency");
        assert_eq!(unkept.google.previous_interaction, "", "continuing needs the history kept");
    }

    #[test]
    fn hard_mask_sends_the_surroundings_with_a_white_selection_mask_and_changes_only_the_selection() {
        let mut app = app(|request, sender| {
            assert!(request.google.hard_mask);
            // The 12 x 10 selection at (5, 7) with a quarter of its size around it: 18 x 16 at (2, 4).
            assert_eq!(request.input_size, [18, 16]);
            assert_eq!(decode_image(request.reference.as_ref().unwrap()).unwrap().dimensions(), (18, 16));
            let mask = decode_image(request.mask.as_ref().unwrap()).unwrap();
            assert_eq!(mask.dimensions(), (18, 16));
            for (x, y, white) in [(0, 0, false), (2, 3, false), (3, 3, true), (14, 12, true), (15, 12, false), (14, 13, false), (17, 15, false)] {
                assert_eq!(mask.get(x, y, 0) > 0.5, white, "mask at ({x},{y})");
            }
            sender.send(DirectEvent::Completed(vec![result("Masked edit", 0)])).unwrap();
        });
        handle(&mut app, "yorusai.remix", &json!({"model":"nano-banana-3","hardMask":true})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        let doc = &app.session.active().unwrap().doc;
        assert_eq!(doc.layers.len(), 2);
        assert_eq!(doc.layers[1].surface().unwrap().content_bounds(), Rect::new(5, 7, 17, 17), "only the selection changes");
    }

    #[test]
    fn google_animation_sheets_become_frame_layers_and_play_in_the_animation_preview() {
        let mut app = app(|request, sender| {
            assert_eq!(request.google.animation_frames, 4);
            assert!(!request.google.hard_mask, "only Nano Banana 3 still images use the hard mask");
            sender.send(DirectEvent::Completed(vec![DirectImage { bytes: quadrants(8, 6), name: "Walk cycle".into(), ..Default::default() }])).unwrap();
        });
        handle(&mut app, "yorusai.remix", &json!({"model":"google-nano-banana-2","output":"animation","frames":4,"hardMask":true})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        assert!(app.ui.yorus_ai.status.starts_with("Animation added as 4 frame layers"), "{}", app.ui.yorus_ai.status);
        let doc = &app.session.active().unwrap().doc;
        let frames: Vec<_> = doc.layers.iter().skip(1).collect();
        assert_eq!(frames.len(), 4);
        assert_eq!(frames.iter().map(|l| l.visible).collect::<Vec<_>>(), vec![true, false, false, false]);
        assert_eq!(frames[0].name, "Walk cycle · frame 1 of 4");
        // Each 4 x 3 cell fills the selection: the first frame is red, the last yellow.
        let first = frames[0].surface().unwrap().rgba(10, 12);
        let last = frames[3].surface().unwrap().rgba(10, 12);
        assert!(first[0] > 0.9 && first[1] < 0.1 && first[2] < 0.1, "{first:?}");
        assert!(last[0] > 0.9 && last[1] > 0.9 && last[2] < 0.1, "{last:?}");
        assert!(app.codex_runtime.animation.is_some(), "the Animation Preview opens");
    }

    #[test]
    fn layered_svg_needs_no_selection_and_opens_as_its_own_document() {
        const SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" width="64" height="48" viewBox="0 0 64 48"><g id="sky"><rect width="64" height="24" fill="#8899cc"/></g><g id="ground"><rect y="24" width="64" height="24" fill="#33aa33"/></g></svg>"##;
        let mut app = app(|request, sender| {
            assert!(request.google.svg);
            assert!(request.reference.is_none(), "the SVG is drawn from the prompt");
            sender
                .send(DirectEvent::Completed(vec![DirectImage {
                    bytes: SVG.as_bytes().to_vec(),
                    name: "Layered SVG".into(),
                    separate: true,
                    ..Default::default()
                }]))
                .unwrap();
        });
        app.services.import = Some(Box::new(|name: &str, bytes: &[u8], options: &photocraft_io::ImportOptions| {
            photocraft_io::import_with_options(name, bytes, options).map(|r| (r.document, r.warnings)).map_err(|e| e.to_string())
        }));
        app.run("select.deselect", json!({})).unwrap();
        let original = app.session.active().unwrap().doc.clone();
        handle(&mut app, "yorusai.remix", &json!({"model":"nano-banana-3","output":"svg","prompt":"A flat landscape icon"})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        assert_eq!(app.session.documents().len(), 2);
        assert_eq!(app.session.documents()[0].doc, original);
        let document = &app.session.active().unwrap().doc;
        assert_eq!((document.size.width, document.size.height), (64, 48));
        assert!(!document.layers.is_empty());
        assert!(configure(&mut app, &json!({"model":"google-nano-banana-2","output":"svg"}), "remix").is_err(), "layered SVG is Nano Banana 3's");
    }

    #[test]
    fn extracted_cutouts_open_centred_at_their_own_size_or_fill_the_area_in_place() {
        let mut app = app(|request, sender| {
            assert_eq!((request.operation.as_str(), request.model.as_str(), request.resolution.as_str()), ("extract", NB3, "1K"));
            assert_eq!((request.google.extract.as_str(), request.google.objects.as_str()), ("objects", "cup\nplate"));
            assert!(request.google.centered);
            assert_eq!(request.input_size, [12, 10]);
            sender
                .send(DirectEvent::Completed(vec![
                    DirectImage { bytes: png([200, 30, 30, 255]), name: "cup".into(), separate: true, ..Default::default() },
                    DirectImage { bytes: png([30, 30, 200, 255]), name: "plate".into(), z_index: 1, ..Default::default() },
                ]))
                .unwrap();
        });
        handle(&mut app, "yorusai.extract", &json!({"kind":"objects","objects":"cup\nplate","centered":true,"resolution":"1K"})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        assert_eq!(app.ui.yorus_ai.status, "Added 2 extracted result(s).");
        assert_eq!(app.session.documents().len(), 2, "a centred cutout has its own canvas");
        let cutout = &app.session.documents()[1].doc;
        assert_eq!((cutout.size.width, cutout.size.height), (3, 2), "at the size it came");
        let source = &app.session.documents()[0].doc;
        assert_eq!(source.layers.len(), 2);
        assert_eq!(source.layers[1].name, "plate");
        assert_eq!(source.layers[1].surface().unwrap().content_bounds(), Rect::new(5, 7, 17, 17));
    }

    #[test]
    fn extract_without_a_selection_reads_the_visible_canvas_and_adds_registered_maps() {
        let mut app = app(|request, sender| {
            assert_eq!(request.input_size, [40, 30]);
            assert_eq!(request.google.extract, "depth");
            assert!(request.google.gray_depth);
            assert!(request.references.is_empty(), "panel references are for remixes");
            sender.send(DirectEvent::Completed(vec![result("Depth (grayscale)", 1), result("Depth map (metric colors)", 0)])).unwrap();
        });
        add_reference(&mut app, "style.png".into(), png([1, 2, 3, 255])).unwrap();
        app.run("select.deselect", json!({})).unwrap();
        assert_eq!(disabled_reason(&app, "extract"), None);
        handle(&mut app, "yorusai.extract", &json!({"kind":"depth"})).unwrap().unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        let doc = &app.session.active().unwrap().doc;
        assert_eq!(doc.layers.iter().map(|l| l.name.as_str()).collect::<Vec<_>>(), vec!["Background", "Depth map (metric colors)", "Depth (grayscale)"]);
        for layer in &doc.layers[1..] {
            assert_eq!(layer.surface().unwrap().content_bounds(), Rect::new(0, 0, 40, 30));
        }
        app.yorus_ai_runtime.keys.google = false;
        assert!(disabled_reason(&app, "extract").unwrap().contains("Google AI Studio"), "Extract always needs the Google key");
    }

    #[test]
    fn key_tests_answer_beside_the_keys_and_never_in_the_saved_status() {
        let mut app = ready_app();
        app.services.yorus_ai_test_key = Some(Box::new(|provider, sender| {
            let answer = if provider == "google" {
                Ok("Google AI Studio key works. Image models: Nano Banana 3.".to_owned())
            } else {
                Err("Replicate rejected the key.".to_owned())
            };
            sender.send(answer).unwrap();
        }));
        app.ui.yorus_ai.status = "Image ready in its saved destination.".into();
        let saved = app.ui.yorus_ai.status.clone();
        app.yorus_ai_runtime.key_provider = "google".into();
        test_key(&mut app).unwrap();
        assert_eq!(app.yorus_ai_runtime.key_message, Some(("Testing the key…".to_owned(), false)));
        poll(&mut app, &egui::Context::default());
        assert_eq!(app.yorus_ai_runtime.key_message, Some(("Google AI Studio key works. Image models: Nano Banana 3.".to_owned(), false)));
        assert_eq!(app.ui.yorus_ai.status, saved);
        app.yorus_ai_runtime.key_provider = "replicate".into();
        test_key(&mut app).unwrap();
        poll(&mut app, &egui::Context::default());
        assert_eq!(app.yorus_ai_runtime.key_message, Some(("Replicate rejected the key.".to_owned(), true)));
        let persisted = serde_json::to_string(&app.ui).unwrap();
        assert!(!persisted.contains("rejected") && !persisted.contains("key works"));
        // Only a saved key is tested, one test at a time; a test that ends unanswered failed.
        app.yorus_ai_runtime.keys.byteplus = false;
        app.yorus_ai_runtime.key_provider = "byteplus".into();
        assert!(test_key(&mut app).is_err());
        app.services.yorus_ai_test_key = Some(Box::new(|_, _| {}));
        app.yorus_ai_runtime.key_provider = "google".into();
        test_key(&mut app).unwrap();
        assert!(test_key(&mut app).is_err(), "one key test at a time");
        poll(&mut app, &egui::Context::default());
        assert_eq!(app.yorus_ai_runtime.key_message.as_ref().map(|(_, failed)| *failed), Some(true));
        assert_eq!(app.ui.yorus_ai.status, saved);
    }

    #[test]
    fn the_test_image_opens_one_1k_nano_banana_3_picture_without_touching_the_settings() {
        let mut app = app(|request, sender| {
            assert_eq!((request.model.as_str(), request.resolution.as_str(), request.ratio.as_str()), (NB3, "1K", "1:1"));
            assert_eq!(request.prompt, TEST_PROMPT);
            assert_eq!(request.google.thinking, "minimal");
            assert!(request.reference.is_none() && request.references.is_empty());
            assert!(!request.google.keep_history, "nothing is kept at Google");
            // As the service does: an empty interaction id for a request Google did not keep.
            sender.send(DirectEvent::Interaction { id: String::new(), text: "A banana.".into() }).unwrap();
            sender.send(DirectEvent::Completed(vec![result("Key test", 0)])).unwrap();
        });
        add_reference(&mut app, "style.png".into(), png([1, 2, 3, 255])).unwrap();
        app.yorus_ai_runtime.last_interaction = "v1_kept".into();
        let mut settings = app.ui.yorus_ai.clone();
        let original = app.session.active().unwrap().doc.clone();
        test_image(&mut app).unwrap();
        poll(&mut app, &egui::Context::default());
        assert!(!app.ui.yorus_ai.error, "{}", app.ui.yorus_ai.status);
        assert_eq!(app.session.documents().len(), 2);
        assert_eq!(app.session.documents()[0].doc, original);
        let document = &app.session.active().unwrap().doc;
        assert_eq!((document.size.width, document.size.height), (3, 2), "the picture opens at its own size");
        settings.status.clone_from(&app.ui.yorus_ai.status);
        assert_eq!(app.ui.yorus_ai, settings);
        assert_eq!(app.yorus_ai_runtime.last_interaction, "v1_kept", "a test picture leaves a kept remix to continue");
        app.yorus_ai_runtime.keys.google = false;
        assert!(test_image(&mut app).is_err());
    }

    #[test]
    fn google_options_are_checked_before_anything_is_sent() {
        let mut app = app(|_, _| panic!("must not call provider"));
        let before = app.ui.yorus_ai.clone();
        for (id, params) in [
            ("yorusai.remix", json!({"model":"nano-banana-3","thinking":"max"})),
            ("yorusai.remix", json!({"search":"bing"})),
            ("yorusai.remix", json!({"output":"gif"})),
            ("yorusai.remix", json!({"model":"google-nano-banana-2","output":"svg"})),
            ("yorusai.remix", json!({"frames":5})),
            ("yorusai.remix", json!({"png":"yes"})),
            ("yorusai.remix", json!({"videoUrl":"x".repeat(600)})),
            ("yorusai.remix", json!({"model":"google-nano-banana-pro","ratio":"8:1"})),
            ("yorusai.remix", json!({"model":"google-nano-banana-2","resolution":"8K"})),
            ("yorusai.upscale", json!({"engine":"magic"})),
            ("yorusai.upscale", json!({"engine":"nano-banana-3","size":"16K"})),
            ("yorusai.layers", json!({"engine":"nano-banana-3","layers":9})),
            ("yorusai.layers", json!({"engine":"nano-banana-3","resolution":"8K"})),
            ("yorusai.extract", json!({"kind":"x-ray"})),
            ("yorusai.extract", json!({"objects":"a\nb\nc\nd\ne\nf\ng\nh\ni\nj\nk"})),
            ("yorusai.extract", json!({"resolution":"8K"})),
            ("yorusai.extract", json!({"mode":"canvas"})),
        ] {
            assert!(handle(&mut app, id, &params).unwrap().is_err(), "{id} {params}");
            assert_eq!(app.ui.yorus_ai, before, "a refused request changes nothing: {params}");
        }
        assert!(!app.yorus_ai_runtime.busy());
    }

    #[test]
    fn google_routes_sizes_prices_and_placement_notes() {
        let keys = DirectKeys { replicate: true, byteplus: true, google: true };
        for model in [NB3, "google-nano-banana-2.1", "google-nano-banana-2", "google-nano-banana-pro"] {
            assert_eq!(provider(model, keys), "google", "{model}");
        }
        assert_eq!(provider("nano-banana-2.1", keys), "replicate");
        let mut s = State::default();
        assert_eq!((route(&s, "upscale", keys), route(&s, "layers", keys), route(&s, "extract", keys)), ("replicate", "byteplus", "google"));
        s.upscale_engine = NB3.into();
        s.layer_engine = NB3.into();
        assert_eq!((route(&s, "upscale", keys), route(&s, "layers", keys)), ("google", "google"));
        assert_eq!(resolutions(NB3), &["1K", "2K", "4K", "8K"]);
        assert!(ratios(NB3).contains(&"8:1") && ratios(NB3).contains(&"1:8"));
        assert!(!ratios("google-nano-banana-pro").contains(&"1:4"));
        assert_eq!(ratios("google-nano-banana-pro").len(), 11, "Auto and ten ratios");
        assert_eq!(nb3_price("8K", 2), "≈ $0.68");
        assert_eq!(nb3_price("1K", 1), "≈ $0.03");
        let wide = State { model: NB3.into(), resolution: "8K".into(), ratio: "8:1".into(), ..Default::default() };
        assert_eq!(preset_size(&wide), [8192, 1024]);
        // The engine places into areas of up to 100 MP and 30,000 px per side.
        assert!(check_size([10_000, 10_000]).is_ok());
        assert!(check_size([30_000, 3_000]).is_ok());
        assert!(check_size([30_001, 1]).is_err());
        assert!(check_size([10_001, 10_000]).is_err());
        assert!(check_size([0, 10]).is_err());
        assert_eq!(
            placement_note(&json!({"grown":{"width":80,"height":60,"scale":2.0}})).unwrap(),
            "The canvas grew to 80 × 60 px to keep every generated pixel."
        );
        assert!(placement_note(&json!({"growSkipped":"not enough memory"})).unwrap().contains("could not grow (not enough memory)"));
        assert_eq!(placement_note(&json!({"layer":3})), None);
        let mut saved = State {
            model: "google-nano-banana-2".into(),
            google_output: "svg".into(),
            animation_frames: 7,
            layer_count: 12,
            extract_kind: "x".into(),
            tool_resolution: "8K".into(),
            upscale_size: "1K".into(),
            ..Default::default()
        };
        normalize(&mut saved);
        assert_eq!(
            (
                saved.google_output.as_str(),
                saved.animation_frames,
                saved.layer_count,
                saved.extract_kind.as_str(),
                saved.tool_resolution.as_str(),
                saved.upscale_size.as_str()
            ),
            ("image", 9, 8, "objects", "2K", "4K")
        );
        // Continuing needs a kept remix; a layered SVG and the other tools start fresh.
        let kept = State { google_keep: true, google_continue: true, ..Default::default() };
        assert_eq!(google_options(&kept, "remix", "v1_a").previous_interaction, "v1_a");
        assert_eq!(google_options(&State { google_keep: false, ..kept.clone() }, "remix", "v1_a").previous_interaction, "");
        assert_eq!(google_options(&State { model: NB3.into(), google_output: "svg".into(), ..kept.clone() }, "remix", "v1_a").previous_interaction, "");
        assert_eq!(google_options(&kept, "extract", "v1_a").previous_interaction, "");
    }
}
