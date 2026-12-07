use std::sync::Arc;

use collections::{HashMap, HashSet};
use gpui::{
    App, AppContext as _, Context, Hsla, RenderImage, Rgba, SharedString, SvgRenderer, Task, Window,
};
use ratex_layout::{LayoutOptions, layout, to_display_list, validate_layout};
use ratex_svg::{SvgColorSyntax, SvgOptions, render_to_svg_with_color_syntax};
use ratex_types::{Color, MathStyle};

use crate::Markdown;

#[derive(Clone, Eq, Hash, PartialEq)]
pub(crate) struct MathFormula {
    latex: SharedString,
    display: bool,
    font_size: u32,
    color: Hsla,
}

impl MathFormula {
    pub(crate) fn new(latex: SharedString, display: bool, font_size: f32, color: Hsla) -> Self {
        Self {
            latex,
            display,
            font_size: (font_size * 100.).round() as u32,
            color,
        }
    }
}

enum MathRender {
    Pending { _task: Task<()> },
    Ready(Option<Arc<RenderImage>>),
}

#[derive(Default)]
pub(crate) struct MathCache(HashMap<MathFormula, MathRender>);

impl MathCache {
    pub(crate) fn get_or_render(
        &mut self,
        formula: MathFormula,
        cx: &mut Context<Markdown>,
    ) -> Option<Arc<RenderImage>> {
        match self.0.entry(formula) {
            std::collections::hash_map::Entry::Occupied(entry) => match entry.get() {
                MathRender::Ready(image) => image.clone(),
                MathRender::Pending { .. } => None,
            },
            std::collections::hash_map::Entry::Vacant(entry) => {
                let formula = entry.key().clone();
                let renderer = cx.svg_renderer();
                let render_image = cx.background_spawn({
                    let formula = formula.clone();
                    async move { render_math(&formula, &renderer) }
                });
                let _task = cx.spawn(async move |markdown, cx| {
                    let image = render_image.await;
                    // The view may have been closed while the image was being rendered.
                    markdown
                        .update(cx, |markdown, cx| {
                            if let Some(render) = markdown.math_cache.0.get_mut(&formula) {
                                *render = MathRender::Ready(image);
                                cx.notify();
                            }
                        })
                        .ok();
                });
                entry.insert(MathRender::Pending { _task });
                None
            }
        }
    }

    pub(crate) fn retain(
        &mut self,
        visible: &HashSet<MathFormula>,
        window: &mut Window,
        cx: &mut App,
    ) {
        self.0.retain(|formula, render| {
            if visible.contains(formula) {
                return true;
            }
            if let MathRender::Ready(Some(image)) = render {
                cx.drop_image(image.clone(), Some(window));
            }
            false
        });
    }

    pub(crate) fn clear(&mut self, cx: &mut App) {
        for (_, render) in self.0.drain() {
            if let MathRender::Ready(Some(image)) = render {
                cx.drop_image(image, None);
            }
        }
    }
}

fn render_math(formula: &MathFormula, renderer: &SvgRenderer) -> Option<Arc<RenderImage>> {
    // Keep SVG generation and raster allocations bounded for arbitrary Markdown files.
    if formula.latex.len() > 4096 {
        return None;
    }
    let parsed = ratex_parser::parse(formula.latex.trim()).ok()?;
    let style = if formula.display {
        MathStyle::Display
    } else {
        MathStyle::Text
    };
    let Rgba { r, g, b, a } = formula.color.into();
    let layout = layout(
        &parsed,
        &LayoutOptions::default()
            .with_style(style)
            .with_color(Color::new(r, g, b, a)),
    );
    validate_layout(&layout).ok()?;

    let font_size = f64::from(formula.font_size) / 100.;
    let width = layout.width * font_size;
    let height = (layout.height + layout.depth) * font_size;
    if !(0.0..=2048.).contains(&width) || !(0.0..=512.).contains(&height) {
        return None;
    }
    let svg = render_to_svg_with_color_syntax(
        &to_display_list(&layout),
        &SvgOptions {
            font_size,
            padding: 1.,
            stroke_width: 1.,
            embed_glyphs: true,
            ..Default::default()
        },
        SvgColorSyntax::Rgb,
    );
    renderer.render_single_frame(svg.as_bytes(), 1.).ok()
}
