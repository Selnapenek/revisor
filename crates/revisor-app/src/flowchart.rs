//! Inline Mermaid flowchart renderer.
//! [`Flowcharts`] turns fenced ` ```mermaid ` flowchart/graph blocks in any markdown `TextView`
//! into a themed [`FlowchartView`] rendered via `merman` (Dagre layout parity) and GPUI's built-in SVG rasterizer.

use crate::theme;
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    button::{Button, ButtonVariants as _},
    scroll::ScrollableElement as _,
    text::{markdown_ast as mdast, MarkdownNode, MarkdownParseContext, MarkdownPlugin},
    Theme as UiTheme, *,
};
use gpui_kit::{black, prelude::*, *};
use merman::svg::{
    DiagramTheme, DiagramThemeCompiler, DiagramThemeSpec, MermaidThemeCompatibility, SvgPipeline,
};
use merman::{MermaidThemeId, OperationControl, ParseOptions, RenderOutput, RenderRequest, Renderer, SvgRequest};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, OnceLock};

/// Cap raw Mermaid source size so untrusted PR descriptions cannot stall layout.
const MAX_SOURCE_BYTES: usize = 32 * 1024;
/// Cap rasterized texture dimension well under GPUI's 8192px sprite atlas limit.
const MAX_RASTER_DIM: f32 = 4096.0;
/// Maximum height for an inline flowchart inside the sidebar.
const INLINE_MAX_HEIGHT: f32 = 360.0;
const MODAL_HEADER_H: f32 = 36.0;
const MIN_ZOOM: f32 = 0.5;
const MAX_ZOOM: f32 = 4.0;
const ZOOM_STEP: f32 = 0.25;
const PAN_STEP: f32 = 120.0;
const MODAL_CONTEXT: &str = "FlowchartModal";

actions!(flowchart, [PanUp, PanDown, PanLeft, PanRight, ZoomIn, ZoomOut, ResetView, CloseModal]);

pub fn init(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("up", PanUp, Some(MODAL_CONTEXT)),
        KeyBinding::new("down", PanDown, Some(MODAL_CONTEXT)),
        KeyBinding::new("left", PanLeft, Some(MODAL_CONTEXT)),
        KeyBinding::new("right", PanRight, Some(MODAL_CONTEXT)),
        KeyBinding::new("+", ZoomIn, Some(MODAL_CONTEXT)),
        KeyBinding::new("=", ZoomIn, Some(MODAL_CONTEXT)),
        KeyBinding::new("shift-=", ZoomIn, Some(MODAL_CONTEXT)),
        KeyBinding::new("-", ZoomOut, Some(MODAL_CONTEXT)),
        KeyBinding::new("0", ResetView, Some(MODAL_CONTEXT)),
        KeyBinding::new("escape", CloseModal, Some(MODAL_CONTEXT)),
    ]);
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct DiagramDims {
    width: f32,
    height: f32,
}

#[derive(Clone)]
struct ParsedFlowchart {
    source: SharedString,
}

/// Theme colors + scale factor that determine when the cached raster needs rebuilding.
#[derive(Clone, PartialEq, Eq)]
struct RenderKey {
    dark: bool,
    background: String,
    node_fill: String,
    node_border: String,
    text: String,
    line: String,
    edge_label_bg: String,
    cluster_fill: String,
    cluster_border: String,
    scale_bits: u32,
}

struct CachedRender {
    key: RenderKey,
    image: Arc<RenderImage>,
    dims: DiagramDims,
}

fn shared_renderer() -> &'static Renderer {
    static RENDERER: OnceLock<Renderer> = OnceLock::new();
    RENDERER.get_or_init(Renderer::new)
}

/// Whether a fenced code block language tag can contain a Mermaid flowchart.
pub fn is_flowchart_lang(lang: Option<&str>) -> bool {
    let Some(lang) = lang.map(str::trim) else {
        return false;
    };
    lang.eq_ignore_ascii_case("mermaid") || lang.eq_ignore_ascii_case("flowchart")
}

/// Check that `source` parses as a valid Mermaid flowchart (`flowchart` or `graph`).
/// Oversized, invalid, or non-flowchart Mermaid blocks return `false` so they fall back to standard code blocks.
fn is_valid_flowchart(source: &str) -> bool {
    let trimmed = source.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_SOURCE_BYTES {
        return false;
    }
    let request = RenderRequest::semantic(trimmed, OperationControl::new()).with_parse_options(ParseOptions::strict());
    matches!(shared_renderer().render(request), Ok(RenderOutput::Semantic(Some(_))))
}

/// Composite `fg` over an opaque `bg` and format as `#rrggbb`.
fn blend_hex(fg: Hsla, bg: Hsla) -> String {
    let f = fg.to_rgb();
    let b = bg.to_rgb();
    let a = f.a.clamp(0.0, 1.0);
    let mix = |fc: f32, bc: f32| ((fc * a + bc * (1.0 - a)).clamp(0.0, 1.0) * 255.0).round() as u8;
    format!("#{:02x}{:02x}{:02x}", mix(f.r, b.r), mix(f.g, b.g), mix(f.b, b.b))
}

fn render_key_from_ui(ui: &UiTheme, scale_factor: f32) -> RenderKey {
    let canvas = ui.colors.list;
    let background = blend_hex(canvas, canvas);
    RenderKey {
        dark: ui.is_dark(),
        node_fill: blend_hex(ui.secondary, canvas),
        node_border: blend_hex(ui.foreground.opacity(0.32), canvas),
        text: blend_hex(ui.foreground, canvas),
        line: blend_hex(ui.foreground.opacity(0.65), canvas),
        edge_label_bg: background.clone(),
        background,
        cluster_fill: blend_hex(ui.muted.opacity(0.6), canvas),
        cluster_border: blend_hex(ui.muted_foreground.opacity(0.45), canvas),
        scale_bits: scale_factor.to_bits(),
    }
}

fn compile_mermaid_theme(key: &RenderKey) -> Option<DiagramTheme> {
    let compat = MermaidThemeCompatibility::default()
        .with_theme_id(MermaidThemeId::Base)
        .with_dark_mode(key.dark)
        .ok()?
        .with_variable("background", key.background.as_str())
        .ok()?
        .with_variable("primaryColor", key.node_fill.as_str())
        .ok()?
        .with_variable("primaryBorderColor", key.node_border.as_str())
        .ok()?
        .with_variable("primaryTextColor", key.text.as_str())
        .ok()?
        .with_variable("textColor", key.text.as_str())
        .ok()?
        .with_variable("lineColor", key.line.as_str())
        .ok()?
        .with_variable("edgeLabelBackground", key.edge_label_bg.as_str())
        .ok()?
        .with_variable("secondaryColor", key.cluster_fill.as_str())
        .ok()?
        .with_variable("tertiaryColor", key.node_fill.as_str())
        .ok()?
        .with_variable("clusterBkg", key.cluster_fill.as_str())
        .ok()?
        .with_variable("clusterBorder", key.cluster_border.as_str())
        .ok()?
        .with_variable("fontSize", "14px")
        .ok()?;
    let spec = DiagramThemeSpec::new().with_mermaid_compatibility(compat);
    DiagramThemeCompiler::new().compile(spec).ok()
}

/// Extract logical `(width, height)` from `<svg ... viewBox="x y w h">` (or `width`/`height` attributes).
fn parse_svg_dims(svg: &str) -> DiagramDims {
    let tag_end = svg.find('>').unwrap_or(svg.len());
    let head = &svg[..tag_end];
    if let Some(pos) = head.find("viewBox=\"") {
        let rest = &head[pos + 9..];
        if let Some(end) = rest.find('"') {
            let nums: Vec<f32> = rest[..end]
                .split(|c: char| c.is_ascii_whitespace() || c == ',')
                .filter(|s| !s.is_empty())
                .filter_map(|s| s.parse::<f32>().ok())
                .collect();
            if nums.len() >= 4 && nums[2] > 0.0 && nums[3] > 0.0 {
                return DiagramDims { width: nums[2], height: nums[3] };
            }
        }
    }
    let attr = |name: &str| -> Option<f32> {
        let pat = format!("{name}=\"");
        let pos = head.find(&pat)? + pat.len();
        let end = head[pos..].find('"')? + pos;
        head[pos..end].trim_end_matches("px").parse::<f32>().ok().filter(|v| *v > 0.0)
    };
    DiagramDims { width: attr("width").unwrap_or(400.0), height: attr("height").unwrap_or(240.0) }
}

fn render_svg_for_key(source: &str, key: &RenderKey) -> Result<(String, DiagramDims), String> {
    let mut svg_req = SvgRequest::default();
    svg_req.pipeline = Some(SvgPipeline::resvg_safe());
    let mut request = RenderRequest::svg(source, OperationControl::new(), svg_req).with_parse_options(ParseOptions::strict());
    if let Some(theme) = compile_mermaid_theme(key) {
        request = request.with_theme(theme);
    }
    let output = shared_renderer().render(request).map_err(|e| e.to_string())?;
    let RenderOutput::Svg(Some(rendered)) = output else {
        return Err("No flowchart diagram detected.".into());
    };
    let svg = rendered.svg().to_string();
    let dims = parse_svg_dims(&svg);
    Ok((svg, dims))
}

/// Effective scale passed to `SvgRenderer::render_single_frame` (which internally applies 2x supersampling).
fn raster_scale(dims: DiagramDims, window_scale: f32) -> f32 {
    let max_dim = dims.width.max(dims.height).max(1.0);
    let max_allowed = (MAX_RASTER_DIM / (max_dim * 2.0)).clamp(0.25, 2.0);
    window_scale.clamp(1.0, 2.0).min(max_allowed)
}

/// Compute rendered diagram dimensions inside the modal canvas where `zoom = 1.0` fits cleanly.
fn fitted_size(dims: DiagramDims, canvas_w: f32, canvas_h: f32, zoom: f32) -> (f32, f32) {
    let pad = 48.0;
    let avail_w = (canvas_w - pad).max(80.0);
    let avail_h = (canvas_h - pad).max(80.0);
    let base = (avail_w / dims.width.max(1.0)).min(avail_h / dims.height.max(1.0));
    let scale = base * zoom;
    (dims.width * scale, dims.height * scale)
}

/// Clamp viewport pan so at least `margin` px of the diagram stays visible inside the canvas.
fn clamp_pan(pan: (f32, f32), diagram: (f32, f32), canvas: (f32, f32)) -> (f32, f32) {
    let margin = 80.0_f32;
    let max_x = ((canvas.0 + diagram.0) * 0.5 - margin).max(0.0);
    let max_y = ((canvas.1 + diagram.1) * 0.5 - margin).max(0.0);
    (pan.0.clamp(-max_x, max_x), pan.1.clamp(-max_y, max_y))
}

fn modal_canvas_size(viewport: gpui_kit::Size<Pixels>) -> (f32, f32, f32, f32) {
    let modal_w = (f32::from(viewport.width) - 80.0).max(360.0);
    let modal_h = (f32::from(viewport.height) - 80.0).max(280.0);
    let canvas_h = (modal_h - MODAL_HEADER_H).max(160.0);
    (modal_w, modal_h, modal_w, canvas_h)
}

fn source_hash(source: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    source.hash(&mut hasher);
    hasher.finish()
}

/// Markdown plugin: fenced `mermaid` / `flowchart` blocks become interactive [`FlowchartView`] cards.
pub struct Flowcharts;

impl MarkdownPlugin for Flowcharts {
    fn is_block(&self) -> bool {
        true
    }

    fn name(&self) -> &str {
        "flowchart"
    }

    fn parse(&self, node: &mdast::Node, _: &MarkdownParseContext<'_>) -> Option<MarkdownNode> {
        let mdast::Node::Code(code) = node else { return None };
        if !is_flowchart_lang(code.lang.as_deref()) {
            return None;
        }
        if !is_valid_flowchart(&code.value) {
            return None;
        }
        let source = SharedString::from(code.value.trim().to_string());
        let raw_markdown = format!("```mermaid\n{}\n```", source);
        let data = ParsedFlowchart { source: source.clone() };
        Some(
            MarkdownNode::new("flowchart", data)
                .text(source)
                .markdown(raw_markdown)
                .accessibility_label("Mermaid flowchart"),
        )
    }

    fn render(&self, node: &MarkdownNode, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let Some(data) = node.data::<ParsedFlowchart>().cloned() else {
            return div().into_any_element();
        };
        let span = node.source_range().unwrap_or(0..0);
        let key = format!("flowchart:{:016x}:{}:{}", source_hash(&data.source), span.start, span.end);
        window
            .use_keyed_state(ElementId::Name(key.into()), cx, |window, cx| FlowchartView::new(data, window, cx))
            .into_any_element()
    }
}

pub struct FlowchartView {
    data: ParsedFlowchart,
    cached: Option<CachedRender>,
    error: Option<String>,
    show_source: bool,
    expanded: bool,
    /// Relative to fitted modal size (`1.0` = Fit).
    zoom: f32,
    /// Pixel offset from modal canvas center.
    pan: (f32, f32),
    focus: FocusHandle,
}

impl FlowchartView {
    fn new(data: ParsedFlowchart, _: &mut Window, cx: &mut Context<Self>) -> Self {
        // Release the GPU sprite atlas texture when this view is dropped.
        cx.on_release(|this: &mut Self, cx| {
            if let Some(cached) = this.cached.take() {
                cx.drop_image(cached.image, None);
            }
        })
        .detach();
        Self {
            data,
            cached: None,
            error: None,
            show_source: false,
            expanded: false,
            zoom: 1.0,
            pan: (0.0, 0.0),
            focus: cx.focus_handle(),
        }
    }

    fn ensure_rendered(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let scale_factor = window.scale_factor().max(2.0);
        let key = render_key_from_ui(cx.theme(), scale_factor);
        if self.cached.as_ref().is_some_and(|c| c.key == key) {
            return;
        }
        match render_svg_for_key(&self.data.source, &key).and_then(|(svg, dims)| {
            let scale = raster_scale(dims, scale_factor);
            cx.svg_renderer()
                .render_single_frame(svg.as_bytes(), scale)
                .map(|image| (image, dims))
                .map_err(|err| err.to_string())
        }) {
            Ok((image, dims)) => {
                if let Some(old) = self.cached.replace(CachedRender { key, image, dims }) {
                    window.drop_image(old.image).ok();
                }
                self.error = None;
            }
            Err(err) => {
                self.error = Some(err);
            }
        }
    }

    fn set_expanded(&mut self, open: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.expanded == open {
            return;
        }
        self.expanded = open;
        if open {
            self.zoom = 1.0;
            self.pan = (0.0, 0.0);
            self.focus.focus(window, cx);
        }
        cx.notify();
    }

    fn clamp_current_pan(&mut self, window: &Window) {
        let Some(cached) = &self.cached else { return };
        let (_, _, canvas_w, canvas_h) = modal_canvas_size(window.viewport_size());
        let diagram = fitted_size(cached.dims, canvas_w, canvas_h, self.zoom);
        self.pan = clamp_pan(self.pan, diagram, (canvas_w, canvas_h));
    }

    fn adjust_zoom(&mut self, delta: f32, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom = (self.zoom + delta).clamp(MIN_ZOOM, MAX_ZOOM);
        self.clamp_current_pan(window);
        self.focus.focus(window, cx);
        cx.notify();
    }

    /// Shift the diagram by `(shift_x, shift_y)` pixels inside the modal viewport.
    fn pan_by(&mut self, shift_x: f32, shift_y: f32, window: &mut Window, cx: &mut Context<Self>) {
        self.pan = (self.pan.0 + shift_x, self.pan.1 + shift_y);
        self.clamp_current_pan(window);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn reset_view(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom = 1.0;
        self.pan = (0.0, 0.0);
        self.focus.focus(window, cx);
        cx.notify();
    }

    fn source_block(&self, id: &'static str, cx: &Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        div()
            .id(id)
            .w_full()
            .p_2p5()
            .overflow_x_scrollbar()
            .font_family(theme.mono_font_family.clone())
            .text_xs()
            .text_color(theme.foreground)
            .whitespace_nowrap()
            .child(self.data.source.clone())
    }

    fn render_overlay(&self, window: &mut Window, cx: &Context<Self>) -> AnyElement {
        let theme = cx.theme();
        let viewport = window.viewport_size();
        let (modal_w, modal_h, canvas_w, canvas_h) = modal_canvas_size(viewport);
        let is_default_view = (self.zoom - 1.0).abs() < 0.01 && self.pan.0.abs() < 0.5 && self.pan.1.abs() < 0.5;
        let zoom_label = if (self.zoom - 1.0).abs() < 0.01 {
            "Fit".to_string()
        } else {
            format!("{}%", (self.zoom * 100.0).round() as u32)
        };

        let header = h_flex()
            .h(px(MODAL_HEADER_H))
            .flex_shrink_0()
            .items_center()
            .justify_between()
            .gap_2()
            .px_3()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(theme::eyebrow("Flowchart", cx))
            .child(
                h_flex()
                    .items_center()
                    .gap_1()
                    .when(!self.show_source, |el| {
                        el.child(
                            Button::new("flowchart-zoom-out")
                                .ghost()
                                .xsmall()
                                .label("-")
                                .tooltip("Zoom out (-)")
                                .on_click(cx.listener(|this, _, window, cx| this.adjust_zoom(-ZOOM_STEP, window, cx))),
                        )
                        .child(
                            Button::new("flowchart-zoom-fit")
                                .ghost()
                                .xsmall()
                                .label(zoom_label)
                                .tooltip("Reset view (0)")
                                .on_click(cx.listener(|this, _, window, cx| this.reset_view(window, cx))),
                        )
                        .child(
                            Button::new("flowchart-zoom-in")
                                .ghost()
                                .xsmall()
                                .label("+")
                                .tooltip("Zoom in (+)")
                                .on_click(cx.listener(|this, _, window, cx| this.adjust_zoom(ZOOM_STEP, window, cx))),
                        )
                    })
                    .child(
                        Button::new("flowchart-overlay-source")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Code)
                            .tooltip(if self.show_source { "Show flowchart" } else { "Show Mermaid source" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.show_source = !this.show_source;
                                this.focus.focus(window, cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("flowchart-overlay-close")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .tooltip("Close (Esc)")
                            .on_click(cx.listener(|this, _, window, cx| this.set_expanded(false, window, cx))),
                    ),
            );

        let body = if self.show_source {
            div()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_y_scrollbar()
                .child(self.source_block("flowchart-overlay-source-code", cx))
                .into_any_element()
        } else if let Some(cached) = &self.cached {
            let image = cached.image.clone();
            let (w, h) = fitted_size(cached.dims, canvas_w, canvas_h, self.zoom);
            let (pan_x, pan_y) = clamp_pan(self.pan, (w, h), (canvas_w, canvas_h));
            let left = (canvas_w - w) * 0.5 + pan_x;
            let top = (canvas_h - h) * 0.5 + pan_y;

            // Camera-direction panning: Up reveals upper nodes (shifts diagram down), Down shifts up, etc.
            let pan_button = |id: &'static str, icon: IconName, tip: &'static str, sx: f32, sy: f32| {
                Button::new(id)
                    .ghost()
                    .xsmall()
                    .icon(icon)
                    .tooltip(tip)
                    .on_click(cx.listener(move |this, _, window, cx| this.pan_by(sx, sy, window, cx)))
            };
            let nav_pad = v_flex()
                .absolute()
                .right_3()
                .bottom_3()
                .items_center()
                .gap_0p5()
                .p_1()
                .rounded_md()
                .border_1()
                .border_color(theme.border)
                .bg(theme.secondary.opacity(0.92))
                .shadow_md()
                .child(pan_button("flowchart-pan-up", IconName::ChevronUp, "Pan up (↑)", 0.0, PAN_STEP))
                .child(
                    h_flex()
                        .items_center()
                        .gap_0p5()
                        .child(pan_button("flowchart-pan-left", IconName::ChevronLeft, "Pan left (←)", PAN_STEP, 0.0))
                        .child(
                            Button::new("flowchart-pan-reset")
                                .ghost()
                                .xsmall()
                                .label("•")
                                .disabled(is_default_view)
                                .tooltip("Reset view (0)")
                                .on_click(cx.listener(|this, _, window, cx| this.reset_view(window, cx))),
                        )
                        .child(pan_button("flowchart-pan-right", IconName::ChevronRight, "Pan right (→)", -PAN_STEP, 0.0)),
                )
                .child(pan_button("flowchart-pan-down", IconName::ChevronDown, "Pan down (↓)", 0.0, -PAN_STEP));

            div()
                .id("flowchart-modal-canvas")
                .relative()
                .flex_1()
                .min_h_0()
                .w_full()
                .overflow_hidden()
                .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
                    let delta = event.delta.pixel_delta(px(24.));
                    this.pan_by(f32::from(delta.x), f32::from(delta.y), window, cx);
                    cx.stop_propagation();
                }))
                .child(
                    img(image)
                        .absolute()
                        .left(px(left))
                        .top(px(top))
                        .w(px(w))
                        .h(px(h))
                        .object_fit(ObjectFit::Contain),
                )
                .child(nav_pad)
                .into_any_element()
        } else {
            self.source_block("flowchart-overlay-fallback", cx).into_any_element()
        };

        deferred(
            anchored().position(point(px(0.), px(0.))).child(
                div()
                    .id("flowchart-overlay-backdrop")
                    .key_context(MODAL_CONTEXT)
                    .track_focus(&self.focus)
                    .on_action(cx.listener(|this, _: &CloseModal, window, cx| this.set_expanded(false, window, cx)))
                    .on_action(cx.listener(|this, _: &PanUp, window, cx| {
                        if !this.show_source {
                            this.pan_by(0.0, PAN_STEP, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &PanDown, window, cx| {
                        if !this.show_source {
                            this.pan_by(0.0, -PAN_STEP, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &PanLeft, window, cx| {
                        if !this.show_source {
                            this.pan_by(PAN_STEP, 0.0, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &PanRight, window, cx| {
                        if !this.show_source {
                            this.pan_by(-PAN_STEP, 0.0, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &ZoomIn, window, cx| {
                        if !this.show_source {
                            this.adjust_zoom(ZOOM_STEP, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &ZoomOut, window, cx| {
                        if !this.show_source {
                            this.adjust_zoom(-ZOOM_STEP, window, cx);
                        }
                    }))
                    .on_action(cx.listener(|this, _: &ResetView, window, cx| {
                        if !this.show_source {
                            this.reset_view(window, cx);
                        }
                    }))
                    .on_click(cx.listener(|this, _, window, cx| this.set_expanded(false, window, cx)))
                    .occlude()
                    .w(viewport.width)
                    .h(viewport.height)
                    .bg(black().opacity(0.65))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        v_flex()
                            .id("flowchart-overlay-modal")
                            .on_click(|_, _, cx| cx.stop_propagation())
                            .w(px(modal_w))
                            .h(px(modal_h))
                            .rounded_lg()
                            .overflow_hidden()
                            .border_1()
                            .border_color(theme.border)
                            .bg(theme.colors.list)
                            .shadow_lg()
                            .child(header)
                            .child(body),
                    ),
            ),
        )
        .with_priority(100)
        .into_any_element()
    }
}

impl Render for FlowchartView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.show_source {
            self.ensure_rendered(window, cx);
        }
        let theme = cx.theme();
        let header = h_flex()
            .items_center()
            .justify_between()
            .gap_1()
            .px_2()
            .py_1()
            .border_b_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(theme::eyebrow("Flowchart", cx))
            .child(
                h_flex()
                    .items_center()
                    .gap_0p5()
                    .child(
                        Button::new("flowchart-source-toggle")
                            .ghost()
                            .xsmall()
                            .icon(IconName::Code)
                            .tooltip(if self.show_source { "Show flowchart" } else { "Show Mermaid source" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_source = !this.show_source;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("flowchart-expand")
                            .ghost()
                            .xsmall()
                            .icon(if self.expanded { IconName::Minimize } else { IconName::Maximize })
                            .tooltip("Expand flowchart")
                            .on_click(cx.listener(|this, _, window, cx| this.set_expanded(!this.expanded, window, cx))),
                    ),
            );

        let body = if self.show_source {
            self.source_block("flowchart-inline-source", cx).into_any_element()
        } else if let Some(cached) = &self.cached {
            let dims = cached.dims;
            let aspect = (dims.width / dims.height.max(1.0)).max(0.1);
            div()
                .id("flowchart-canvas")
                .w_full()
                .p_2()
                .cursor_pointer()
                .flex()
                .justify_center()
                .on_click(cx.listener(|this, _, window, cx| this.set_expanded(true, window, cx)))
                .child(
                    div()
                        .w_full()
                        .max_w(px(dims.width))
                        .max_h(px(INLINE_MAX_HEIGHT))
                        .aspect_ratio(aspect)
                        .child(img(cached.image.clone()).size_full().object_fit(ObjectFit::Contain)),
                )
                .into_any_element()
        } else {
            let err = self.error.clone().unwrap_or_else(|| "Could not render flowchart.".into());
            v_flex()
                .child(div().px_2().pt_2().text_xs().text_color(theme.danger).child(err))
                .child(self.source_block("flowchart-inline-fallback", cx))
                .into_any_element()
        };

        v_flex()
            .my_2()
            .w_full()
            .rounded_md()
            .overflow_hidden()
            .border_1()
            .border_color(theme.border)
            .bg(theme.colors.list)
            .child(header)
            .child(body)
            .when(self.expanded, |el| el.child(self.render_overlay(window, cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        blend_hex, clamp_pan, fitted_size, is_flowchart_lang, is_valid_flowchart, parse_svg_dims, raster_scale,
        render_svg_for_key, DiagramDims, RenderKey, MAX_RASTER_DIM, MAX_SOURCE_BYTES,
    };
    use gpui_kit::{rgb, Hsla, SvgRenderer};
    use std::sync::Arc;

    fn dark_test_key() -> RenderKey {
        RenderKey {
            dark: true,
            background: "#181a1d".into(),
            node_fill: "#202226".into(),
            node_border: "#4d4f55".into(),
            text: "#bcbec4".into(),
            line: "#82858c".into(),
            edge_label_bg: "#25262a".into(),
            cluster_fill: "#1d1f23".into(),
            cluster_border: "#45484f".into(),
            scale_bits: 1.0_f32.to_bits(),
        }
    }

    #[test]
    fn recognizes_flowchart_languages() {
        assert!(is_flowchart_lang(Some("mermaid")));
        assert!(is_flowchart_lang(Some("Mermaid")));
        assert!(is_flowchart_lang(Some("flowchart")));
        assert!(!is_flowchart_lang(Some("rust")));
        assert!(!is_flowchart_lang(None));
    }

    #[test]
    fn validates_flowchart_and_graph_and_rejects_others() {
        assert!(is_valid_flowchart("flowchart TD\n  A[Start] --> B{Valid?}\n  B -->|Yes| C[Done]"));
        assert!(is_valid_flowchart("graph LR\n  A --> B"));
        // Non-flowchart Mermaid diagrams fall back to normal code blocks.
        assert!(!is_valid_flowchart("pie\n  \"A\" : 10\n  \"B\" : 20"));
        // Invalid syntax falls back cleanly.
        assert!(!is_valid_flowchart("flowchart TD\n  subgraph Unclosed\n    A --> B"));
        assert!(!is_valid_flowchart("   "));
        // Oversized input is rejected before layout.
        let huge = format!("flowchart TD\n{}", "A --> B\n".repeat(MAX_SOURCE_BYTES / 4));
        assert!(!is_valid_flowchart(&huge));
    }

    #[test]
    fn renders_resvg_safe_svg_without_foreign_object_or_literal_quotes() {
        let src = r#"flowchart LR
  EM["EM /knowledge pages<br/>(em_knowledge_tab)"] -->|"knowledge* GraphQL"| KS["KnowledgeService<br/>(estate-manager-api)"]
  EM -->|"Add info / Wrong info / Request research"| KF[("KnowledgeFlag queue (Alix)")]
  KS -->|"/call (existing SOS transport)"| SOS["SOS definition-service"]
  KF -->|"admin accepts, relays fix"| SOS"#;
        let (svg, dims) = render_svg_for_key(src, &dark_test_key()).expect("merman renders diamond");

        assert!(svg.contains("<svg") && svg.contains("</svg>"));
        assert!(!svg.contains("<foreignObject"));
        assert!(!svg.contains("<script"));
        assert!(svg.contains("KnowledgeService"));
        assert!(svg.contains("SOS definition"));
        assert!(!svg.contains("\"/call"));
        assert!(dims.width > 0.0 && dims.height > 0.0);

        let renderer = SvgRenderer::new(Arc::new(()));
        let image = renderer
            .render_single_frame(svg.as_bytes(), raster_scale(dims, 1.0))
            .expect("GPUI SvgRenderer should rasterize merman SVG");
        let px_size = image.size(0);
        assert!(px_size.width.0 > 0 && px_size.height.0 > 0);
    }

    #[test]
    fn blends_translucent_colors_into_opaque_hex() {
        let bg = Hsla::from(rgb(0x181a1d));
        let fg = Hsla::from(rgb(0xffffff)).opacity(0.5);
        let hex = blend_hex(fg, bg);
        assert_eq!(hex.len(), 7);
        assert!(hex.starts_with('#'));
        assert_eq!(blend_hex(bg, bg), "#181a1d");
    }

    #[test]
    fn parses_svg_viewbox_dimensions() {
        let dims = parse_svg_dims(r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 640.5 320.25">"#);
        assert_eq!(dims, DiagramDims { width: 640.5, height: 320.25 });
    }

    #[test]
    fn caps_raster_scale_for_large_diagrams() {
        let small = DiagramDims { width: 300.0, height: 200.0 };
        assert_eq!(raster_scale(small, 2.0), 2.0);

        let huge = DiagramDims { width: 3000.0, height: 500.0 };
        let scale = raster_scale(huge, 2.0);
        assert!(huge.width * scale * 2.0 <= MAX_RASTER_DIM + 1.0);
    }

    #[test]
    fn sample_pr_and_ai_flowcharts_parse_and_render() {
        let pr_desc = "flowchart TD\n\
            A[Checkout request] --> B{Has coupon code?}\n\
            B -->|No| E[Charge tax on subtotal]\n\
            B -->|Yes| C{Active coupon?}\n\
            C -->|Expired / unknown| E\n\
            C -->|Valid| D[Apply discount]\n\
            D --> F[Tax discounted subtotal]";
        let ai_summary = "flowchart TD\n\
            A[checkoutSummary] --> B[findCoupon]\n\
            B --> C[cartTotals]\n\
            C --> D[discountFor]\n\
            C --> E[tax = subtotal * TAX_RATE]";
        let multiline = "flowchart LR\n  A[Line 1<br/>Line 2] --> B[\"Check / save\"]";

        let key = dark_test_key();
        let renderer = SvgRenderer::new(Arc::new(()));
        for src in [pr_desc, ai_summary, multiline] {
            assert!(is_valid_flowchart(src));
            let (svg, dims) = render_svg_for_key(src, &key).expect("sample flowchart renders");
            assert!(svg.contains("<svg") && svg.contains("</svg>"));
            assert!(!svg.contains("<foreignObject"));
            assert!(dims.width > 0.0 && dims.height > 0.0);
            let image = renderer
                .render_single_frame(svg.as_bytes(), raster_scale(dims, 1.0))
                .expect("GPUI SvgRenderer should rasterize flowchart SVG");
            let px_size = image.size(0);
            assert!(px_size.width.0 > 0 && px_size.height.0 > 0);
        }
    }

    #[test]
    fn zoom_scales_monotonically_from_fit_and_pan_clamps() {
        let dims = DiagramDims { width: 280.0, height: 360.0 };
        let (w1, h1) = fitted_size(dims, 1320.0, 784.0, 1.0);
        let (w2, h2) = fitted_size(dims, 1320.0, 784.0, 1.25);
        assert!(w2 > w1 && h2 > h1, "zooming in from Fit must enlarge the diagram");
        assert!(h1 <= 784.0 && w1 <= 1320.0);

        let p = clamp_pan((120.0, -120.0), (w1, h1), (1320.0, 784.0));
        assert_eq!(p, (120.0, -120.0));
        let extreme = clamp_pan((5000.0, -5000.0), (w1, h1), (1320.0, 784.0));
        assert!(extreme.0 < 5000.0 && extreme.0 > 0.0);
        assert!(extreme.1 > -5000.0 && extreme.1 < 0.0);
    }
}
