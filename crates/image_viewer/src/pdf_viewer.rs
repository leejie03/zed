use std::io::Read as _;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::Arc;

use anyhow::{Context as _, Result, anyhow, ensure};
use gpui::{
    AppContext as _, Entity, EntityId, EventEmitter, FocusHandle, Focusable, RenderImage, Task, img,
};
use hayro::hayro_interpret::InterpreterSettings;
use hayro::hayro_syntax::{LoadPdfError, Pdf};
use hayro::vello_cpu::color::palette::css::WHITE;
use hayro::{PixmapSettings, RenderCache, RenderSettings};
use project::{Project, ProjectEntryId, ProjectPath};
use ui::{Button, prelude::*};
use workspace::{Item, Pane, ProjectItem, item::TabContentParams};

const MAX_PDF_BYTES: u64 = 128 * 1024 * 1024;
const MAX_RASTER_EDGE: f32 = 2048.;

pub(crate) struct PdfItem {
    path: ProjectPath,
    name: SharedString,
    entry_id: Option<ProjectEntryId>,
    document: Arc<Pdf>,
}

impl project::ProjectItem for PdfItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let project = project.read(cx);
        let worktree = project.worktree_for_id(path.worktree_id, cx)?.read(cx);
        if !worktree.is_local() {
            return None;
        }
        let absolute_path = worktree.absolutize(&path.path);
        if !absolute_path.extension()?.eq_ignore_ascii_case("pdf") {
            return None;
        }
        let name = absolute_path
            .file_name()?
            .to_string_lossy()
            .into_owned()
            .into();
        let entry_id = project.entry_for_path(path, cx).map(|entry| entry.id);
        let path = path.clone();
        let fs = project.fs().clone();

        Some(cx.spawn(async move |cx| {
            let file = fs.open_sync(&absolute_path).await?;
            let document = cx
                .background_spawn(async move {
                    let mut bytes = Vec::new();
                    file.take(MAX_PDF_BYTES + 1).read_to_end(&mut bytes)?;
                    ensure!(
                        bytes.len() as u64 <= MAX_PDF_BYTES,
                        "PDF preview supports files up to 128 MiB"
                    );
                    parse_pdf(bytes)
                })
                .await?;
            Ok(cx.new(|_| Self {
                path,
                name,
                entry_id,
                document: Arc::new(document),
            }))
        }))
    }

    fn entry_id(&self, _: &App) -> Option<ProjectEntryId> {
        self.entry_id
    }

    fn project_path(&self, _: &App) -> Option<ProjectPath> {
        Some(self.path.clone())
    }

    fn is_dirty(&self) -> bool {
        false
    }
}

pub(crate) struct PdfView {
    item: Entity<PdfItem>,
    focus: FocusHandle,
    page: usize,
    zoom: u16,
    image: Option<Result<Arc<RenderImage>, SharedString>>,
    _render: Task<()>,
}

impl PdfView {
    fn show_page(&mut self, page: usize, zoom: u16, cx: &mut Context<Self>) {
        self.page = page;
        self.zoom = zoom;
        self.clear_image(cx);
        let document = self.item.read(cx).document.clone();
        let render = cx.background_spawn(async move { render_page(&document, page, zoom) });
        self._render = cx.spawn(async move |this, cx| {
            let result = render
                .await
                .map_err(|error| SharedString::from(error.to_string()));
            if let Err(error) = this.update(cx, |this, cx| {
                this.image = Some(result);
                cx.notify();
            }) {
                log::trace!("PDF tab closed before rendering finished: {error}");
            }
        });
        cx.notify();
    }

    fn clear_image(&mut self, cx: &mut App) {
        if let Some(Ok(image)) = self.image.take() {
            cx.drop_image(image, None);
        }
    }
}

impl Render for PdfView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let page_count = self.item.read(cx).document.pages().len();
        let content = match &self.image {
            Some(Ok(image)) => img(image.clone()).flex_none().into_any_element(),
            Some(Err(error)) => Label::new(error.clone())
                .color(Color::Error)
                .into_any_element(),
            None => Label::new("Rendering PDF…").into_any_element(),
        };
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .child(
                h_flex()
                    .gap_2()
                    .p_2()
                    .child(
                        Button::new("previous-page", "Previous")
                            .disabled(self.page == 0)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_page(this.page.saturating_sub(1), this.zoom, cx);
                            })),
                    )
                    .child(Label::new(format!(
                        "Page {} of {page_count}",
                        self.page + 1
                    )))
                    .child(
                        Button::new("next-page", "Next")
                            .disabled(self.page + 1 >= page_count)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_page(this.page + 1, this.zoom, cx);
                            })),
                    )
                    .child(
                        Button::new("zoom-out", "Zoom out")
                            .disabled(self.zoom == 50)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_page(this.page, this.zoom - 25, cx);
                            })),
                    )
                    .child(Label::new(format!("{}%", self.zoom)))
                    .child(
                        Button::new("zoom-in", "Zoom in")
                            .disabled(self.zoom == 250)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.show_page(this.page, this.zoom + 25, cx);
                            })),
                    ),
            )
            .child(
                div()
                    .id(("pdf-page", self.page))
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .p_3()
                    .child(content),
            )
    }
}

impl Focusable for PdfView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl EventEmitter<()> for PdfView {}

impl Item for PdfView {
    type Event = ();

    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.item.read(cx).name.clone()
    }

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        Label::new(self.tab_content_text(params.detail.unwrap_or_default(), cx))
            .single_line()
            .color(params.text_color())
            .into_any_element()
    }

    fn for_each_project_item(
        &self,
        cx: &App,
        callback: &mut dyn FnMut(EntityId, &dyn project::ProjectItem),
    ) {
        callback(self.item.entity_id(), self.item.read(cx));
    }

    fn show_toolbar(&self) -> bool {
        false
    }
}

impl ProjectItem for PdfView {
    type Item = PdfItem;

    fn for_project_item(
        _: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<PdfItem>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        cx.on_release(Self::clear_image).detach();
        let mut view = Self {
            item,
            focus: cx.focus_handle(),
            page: 0,
            zoom: 100,
            image: None,
            _render: Task::ready(()),
        };
        view.show_page(0, 100, cx);
        view
    }
}

fn parse_pdf(bytes: Vec<u8>) -> Result<Pdf> {
    let document = catch_unwind(AssertUnwindSafe(|| Pdf::new(Arc::new(bytes))))
        .map_err(|_| anyhow!("Could not read PDF"))?
        .map_err(|error| match error {
            LoadPdfError::Decryption(_) => anyhow!("Password-protected PDFs are not supported"),
            _ => anyhow!("The file is not a valid PDF"),
        })?;
    ensure!(!document.pages().is_empty(), "This PDF has no pages");
    Ok(document)
}

fn render_page(document: &Pdf, index: usize, zoom: u16) -> Result<Arc<RenderImage>> {
    let page = document
        .pages()
        .get(index)
        .context("Page is out of range")?;
    let (width, height) = page.render_dimensions();
    ensure!(
        width.is_finite() && height.is_finite() && width > 0. && height > 0.,
        "Invalid PDF page dimensions"
    );
    let scale = (f32::from(zoom) / 100.).min(MAX_RASTER_EDGE / width.max(height));
    ensure!(
        width * scale >= 1. && height * scale >= 1.,
        "PDF page is too narrow or short"
    );
    let pixmap = catch_unwind(AssertUnwindSafe(|| {
        hayro::render(
            page,
            &RenderCache::new(),
            &InterpreterSettings::default(),
            &RenderSettings::default(),
            &PixmapSettings {
                x_scale: scale,
                y_scale: scale,
                bg_color: WHITE,
            },
        )
    }))
    .map_err(|_| anyhow!("Could not render this PDF page"))?;
    let bgra = pixmap
        .data()
        .iter()
        .flat_map(|pixel| [pixel.b, pixel.g, pixel.r, pixel.a])
        .collect();
    let pixels = image::RgbaImage::from_raw(pixmap.width().into(), pixmap.height().into(), bgra)
        .context("Invalid PDF raster output")?;
    Ok(Arc::new(RenderImage::new(vec![image::Frame::new(pixels)])))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write as _;

    #[test]
    fn pdf_preview_renders_a_page_and_rejects_invalid_input() {
        let drawing = "1 0 0 rg 0 0 36 72 re f";
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_string(),
            "<< /Type /Pages /Count 1 /Kids [3 0 R] >>".to_string(),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 72 72] /Contents 4 0 R >>".to_string(),
            format!(
                "<< /Length {} >>\nstream\n{drawing}\nendstream",
                drawing.len()
            ),
        ];
        let mut bytes = b"%PDF-1.4\n".to_vec();
        let mut offsets = Vec::new();
        for (index, object) in objects.iter().enumerate() {
            offsets.push(bytes.len());
            write!(bytes, "{} 0 obj\n{object}\nendobj\n", index + 1).unwrap();
        }
        let xref = bytes.len();
        write!(bytes, "xref\n0 5\n0000000000 65535 f \n").unwrap();
        for offset in offsets {
            writeln!(bytes, "{offset:010} 00000 n ").unwrap();
        }
        write!(
            bytes,
            "trailer\n<< /Size 5 /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n"
        )
        .unwrap();

        let pdf = parse_pdf(bytes).expect("valid PDF was rejected");
        let image = render_page(&pdf, 0, 100).expect("first PDF page failed to render");
        assert_eq!(&image.as_bytes(0).unwrap()[..4], &[0, 0, 255, 255]);
        assert!(render_page(&pdf, 1, 100).is_err());
        assert!(parse_pdf(b"not a PDF".to_vec()).is_err());
    }
}
