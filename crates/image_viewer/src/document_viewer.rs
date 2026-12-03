use std::{
    fs::File,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, OnceLock},
    time::{Duration, Instant},
};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use calamine::{Data, Reader, open_workbook_auto};
use file_icons::FileIcons;
use gpui::{
    App, ClipboardItem, Context, Entity, EventEmitter, FocusHandle, Focusable, KeyDownEvent,
    Render, RenderImage, ScrollDelta, ScrollEvent, Task, WeakEntity, Window, img, px,
};
use image::{Frame, RgbaImage};
use pdfium_render::prelude::*;
use project::{
    Project, ProjectEntryId, ProjectPath,
    image_store::{is_media_file, is_previewable_non_text_file, is_spreadsheet_file},
};
use ui::{Button, ButtonStyle, IconButton, IconName, IconSize, Tooltip, prelude::*};
use util::{ResultExt, command::new_std_command};
use workspace::{
    ItemId, Pane, Workspace, WorkspaceId, delete_unloaded_items,
    item::{Item, ItemBufferKind, ProjectItem, SerializableItem},
};

const PAGES_PER_WINDOW: i32 = 16;
const SPREADSHEET_ROWS_PER_PAGE: usize = 300;
const MIN_ZOOM: f32 = 0.5;
const MAX_ZOOM: f32 = 3.0;
const BASE_PAGE_DISPLAY_WIDTH: f32 = 820.0;

#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewerKind {
    Document,
    Spreadsheet,
    Media,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SpreadsheetMode {
    Table,
    Pdf,
}

struct DocumentItem {
    path: ProjectPath,
    local_path: PathBuf,
    entry_id: Option<ProjectEntryId>,
    kind: ViewerKind,
}

impl project::ProjectItem for DocumentItem {
    fn try_open(
        project: &Entity<Project>,
        path: &ProjectPath,
        cx: &mut App,
    ) -> Option<Task<Result<Entity<Self>>>> {
        let absolute_path = project.read(cx).absolute_path(path, cx)?;
        if !is_previewable_non_text_file(&absolute_path) {
            return None;
        }
        let kind = if is_media_file(&absolute_path) {
            ViewerKind::Media
        } else if is_spreadsheet_file(&absolute_path) {
            ViewerKind::Spreadsheet
        } else {
            ViewerKind::Document
        };
        let entry_id = project
            .read(cx)
            .entry_for_path(path, cx)
            .map(|entry| entry.id);
        let path = path.clone();
        #[cfg(target_os = "windows")]
        if let Some(remote::RemoteConnectionOptions::Wsl(options)) =
            project.read(cx).remote_connection_options(cx)
        {
            let local_path = remote::wsl_path_to_windows_path(options, &absolute_path);
            return Some(cx.spawn(async move |cx| {
                let local_path = local_path.await?;
                Ok(cx.new(|_| Self {
                    path,
                    local_path,
                    entry_id,
                    kind,
                }))
            }));
        }
        if project.read(cx).remote_client().is_some() {
            return Some(Task::ready(Err(anyhow!(
                "Document and media preview currently supports local and WSL files. Download this file to preview it locally."
            ))));
        }
        Some(Task::ready(Ok(cx.new(|_| Self {
            path,
            local_path: absolute_path,
            entry_id,
            kind,
        }))))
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

struct PreparedDocument {
    _directory: tempfile::TempDir,
    pdf_path: PathBuf,
}

struct PageImage {
    page_index: i32,
    image: Arc<RenderImage>,
    width: u32,
    height: u32,
    pages: i32,
}

struct RenderedWindow {
    total_pages: i32,
    pages: Vec<PageImage>,
}

struct SpreadsheetSheet {
    name: String,
    rows: Vec<Vec<String>>,
    col_count: usize,
}

struct LoadedSpreadsheet {
    sheets: Vec<SpreadsheetSheet>,
}

struct MediaPreviewInfo {
    is_video: bool,
    extension: String,
    file_size_bytes: u64,
    thumbnail: Option<Arc<RenderImage>>,
    thumb_width: u32,
    thumb_height: u32,
}

struct DocumentView {
    item: Entity<DocumentItem>,
    focus: FocusHandle,
    kind: ViewerKind,
    spreadsheet_mode: SpreadsheetMode,
    document: Option<Arc<PreparedDocument>>,
    window_start_page: i32,
    total_pages: i32,
    rendered_pages: Vec<PageImage>,
    spreadsheet: Option<LoadedSpreadsheet>,
    active_sheet: usize,
    spreadsheet_row_page: usize,
    copied_notice: Option<String>,
    media: Option<MediaPreviewInfo>,
    error: Option<String>,
    loading: bool,
    zoom: f32,
    rendered_zoom: f32,
    task: Option<Task<()>>,
    zoom_rerender_task: Option<Task<()>>,
    copied_clear_task: Option<Task<()>>,
}

impl EventEmitter<()> for DocumentView {}

impl Focusable for DocumentView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl ProjectItem for DocumentView {
    type Item = DocumentItem;

    fn for_project_item(
        _: Entity<Project>,
        _: Option<&Pane>,
        item: Entity<DocumentItem>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let kind = item.read(cx).kind;
        let mut view = Self {
            item,
            focus: cx.focus_handle(),
            kind,
            spreadsheet_mode: SpreadsheetMode::Table,
            document: None,
            window_start_page: 0,
            total_pages: 0,
            rendered_pages: Vec::new(),
            spreadsheet: None,
            active_sheet: 0,
            spreadsheet_row_page: 0,
            copied_notice: None,
            media: None,
            error: None,
            loading: false,
            zoom: 1.0,
            rendered_zoom: 1.0,
            task: None,
            zoom_rerender_task: None,
            copied_clear_task: None,
        };
        view.reload(window, cx);
        cx.on_release_in(window, |this, window, _| {
            this.clear_images(window);
        })
        .detach();
        view
    }
}

impl Item for DocumentView {
    type Event = ();
    fn tab_content_text(&self, _: usize, cx: &App) -> SharedString {
        self.item
            .read(cx)
            .local_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
            .into()
    }
    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        Some(
            self.item
                .read(cx)
                .local_path
                .to_string_lossy()
                .into_owned()
                .into(),
        )
    }
    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        FileIcons::get_icon(&self.item.read(cx).local_path, cx).map(Icon::from_path)
    }
    fn for_each_project_item(
        &self,
        cx: &App,
        callback: &mut dyn FnMut(gpui::EntityId, &dyn project::ProjectItem),
    ) {
        callback(self.item.entity_id(), self.item.read(cx));
    }
    fn buffer_kind(&self, _: &App) -> ItemBufferKind {
        ItemBufferKind::Singleton
    }
    fn capability(&self, _: &App) -> language::Capability {
        language::Capability::ReadOnly
    }
}

impl DocumentView {
    fn clear_pages(&mut self, window: &mut Window) {
        for page in self.rendered_pages.drain(..) {
            window.drop_image(page.image).log_err();
        }
    }

    fn clear_images(&mut self, window: &mut Window) {
        self.clear_pages(window);
        if let Some(media) = self.media.take() {
            if let Some(thumb) = media.thumbnail {
                window.drop_image(thumb).log_err();
            }
        }
    }

    fn replace_pages(&mut self, rendered: RenderedWindow, zoom: f32, window: &mut Window) {
        self.clear_pages(window);
        self.total_pages = rendered.total_pages;
        self.rendered_pages = rendered.pages;
        self.rendered_zoom = zoom;
    }

    fn is_showing_pdf(&self) -> bool {
        self.kind == ViewerKind::Document
            || (self.kind == ViewerKind::Spreadsheet
                && self.spreadsheet_mode == SpreadsheetMode::Pdf)
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.zoom_rerender_task = None;
        self.loading = true;
        self.error = None;
        let path = self.item.read(cx).local_path.clone();

        match self.kind {
            ViewerKind::Media => {
                let load = cx.background_spawn(async move { load_media_info(&path) });
                self.task = Some(cx.spawn_in(window, async move |this, cx| {
                    let result = load.await;
                    this.update_in(cx, |this, window, cx| {
                        this.loading = false;
                        this.clear_images(window);
                        match result {
                            Ok(info) => this.media = Some(info),
                            Err(error) => this.error = Some(format!("{error:#}")),
                        }
                        cx.notify();
                    })
                    .log_err();
                }));
            }
            ViewerKind::Spreadsheet if self.spreadsheet_mode == SpreadsheetMode::Table => {
                let load = cx.background_spawn(async move { load_spreadsheet(&path) });
                self.task = Some(cx.spawn_in(window, async move |this, cx| {
                    let result = load.await;
                    this.update_in(cx, |this, _, cx| {
                        this.loading = false;
                        match result {
                            Ok(spreadsheet) => {
                                if this.active_sheet >= spreadsheet.sheets.len() {
                                    this.active_sheet = 0;
                                }
                                this.spreadsheet_row_page = 0;
                                this.spreadsheet = Some(spreadsheet);
                            }
                            Err(error) => this.error = Some(format!("{error:#}")),
                        }
                        cx.notify();
                    })
                    .log_err();
                }));
            }
            ViewerKind::Document | ViewerKind::Spreadsheet => {
                let zoom = self.zoom;
                let prepare = cx.background_spawn(async move {
                    let document = Arc::new(prepare_document(&path)?);
                    let rendered = render_page_window(&document, 0, PAGES_PER_WINDOW, zoom)?;
                    anyhow::Ok((document, rendered))
                });
                self.task = Some(cx.spawn_in(window, async move |this, cx| {
                    let result = prepare.await;
                    this.update_in(cx, |this, window, cx| {
                        this.loading = false;
                        match result {
                            Ok((document, rendered)) => {
                                this.window_start_page = 0;
                                this.document = Some(document);
                                this.replace_pages(rendered, zoom, window);
                            }
                            Err(error) => this.error = Some(format!("{error:#}")),
                        }
                        cx.notify();
                    })
                    .log_err();
                }));
            }
        }
        cx.notify();
    }

    fn show_page_window(&mut self, start_page: i32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(document) = self.document.clone() else {
            return;
        };
        if self.total_pages <= 0 || start_page < 0 || start_page >= self.total_pages {
            return;
        }
        self.zoom_rerender_task = None;
        self.loading = true;
        self.error = None;
        let zoom = self.zoom;
        let render = cx.background_spawn(async move {
            render_page_window(&document, start_page, PAGES_PER_WINDOW, zoom)
        });
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = render.await;
            this.update_in(cx, |this, window, cx| {
                this.loading = false;
                match result {
                    Ok(rendered) => {
                        this.window_start_page = start_page;
                        this.replace_pages(rendered, zoom, window);
                    }
                    Err(error) => this.error = Some(format!("{error:#}")),
                }
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn set_zoom(&mut self, new_zoom: f32, window: &mut Window, cx: &mut Context<Self>) {
        let clamped = new_zoom.clamp(MIN_ZOOM, MAX_ZOOM);
        if (clamped - self.zoom).abs() < 0.001 {
            return;
        }
        self.zoom = clamped;
        cx.notify();

        if !self.is_showing_pdf() || self.document.is_none() {
            return;
        }
        // Re-render at crisp resolution after brief debounce when zoom changed meaningfully.
        if (self.zoom - self.rendered_zoom).abs() >= 0.12 {
            let target_start = self.window_start_page;
            self.zoom_rerender_task = Some(cx.spawn_in(window, async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(200))
                    .await;
                this.update_in(cx, |this, window, cx| {
                    if !this.loading && (this.zoom - this.rendered_zoom).abs() >= 0.12 {
                        this.show_page_window(target_start, window, cx);
                    }
                })
                .log_err();
            }));
        }
    }

    fn handle_scroll(&mut self, event: &ScrollEvent, window: &mut Window, cx: &mut Context<Self>) {
        if !self.is_showing_pdf() {
            return;
        }
        if event.modifiers.control || event.modifiers.platform {
            let delta: f32 = match event.delta {
                ScrollDelta::Pixels(pixels) => pixels.y.into(),
                ScrollDelta::Lines(lines) => lines.y * 20.0,
            };
            let factor = if delta > 0.0 { 1.12 } else { 1.0 / 1.12 };
            self.set_zoom(self.zoom * factor, window, cx);
            cx.stop_propagation();
        }
    }

    fn handle_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_showing_pdf() {
            return;
        }
        let key = event.keystroke.key.as_str();
        let ctrl = event.keystroke.modifiers.control || event.keystroke.modifiers.platform;
        if ctrl {
            match key {
                "=" | "+" => {
                    self.set_zoom(self.zoom * 1.2, window, cx);
                    cx.stop_propagation();
                }
                "-" => {
                    self.set_zoom(self.zoom / 1.2, window, cx);
                    cx.stop_propagation();
                }
                "0" => {
                    self.set_zoom(1.0, window, cx);
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }
        if self.total_pages > PAGES_PER_WINDOW && !self.loading {
            match key {
                "right" | "pagedown" => {
                    let next = self.window_start_page + PAGES_PER_WINDOW;
                    if next < self.total_pages {
                        self.show_page_window(next, window, cx);
                        cx.stop_propagation();
                    }
                }
                "left" | "pageup" => {
                    let prev = (self.window_start_page - PAGES_PER_WINDOW).max(0);
                    if prev != self.window_start_page {
                        self.show_page_window(prev, window, cx);
                        cx.stop_propagation();
                    }
                }
                _ => {}
            }
        }
    }

    fn copy_cell(&mut self, value: String, window: &mut Window, cx: &mut Context<Self>) {
        if value.is_empty() {
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(value));
        self.copied_notice = Some("Copied cell".to_string());
        self.copied_clear_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_secs(2)).await;
            this.update(cx, |this, cx| {
                this.copied_notice = None;
                cx.notify();
            })
            .log_err();
        }));
        cx.notify();
    }

    fn open_externally(&self, cx: &mut Context<Self>) {
        let path = self.item.read(cx).local_path.clone();
        cx.open_with_system(&path);
    }

    fn reveal_in_explorer(&self, cx: &mut Context<Self>) {
        let path = self.item.read(cx).local_path.clone();
        cx.reveal_path(&path);
    }

    fn render_toolbar(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let has_prev_window = self.window_start_page > 0;
        let has_next_window = self.window_start_page + PAGES_PER_WINDOW < self.total_pages;
        let window_end_page =
            (self.window_start_page + self.rendered_pages.len() as i32).min(self.total_pages);

        h_flex()
            .w_full()
            .justify_between()
            .gap_2()
            .px_3()
            .py_1p5()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(cx.theme().colors().toolbar_background)
            .child(
                h_flex()
                    .gap_2()
                    .when(self.is_showing_pdf(), |bar| {
                        bar.when(self.total_pages > PAGES_PER_WINDOW, |bar| {
                            bar.child(
                                IconButton::new("prev-window", IconName::ChevronLeft)
                                    .icon_size(IconSize::Small)
                                    .disabled(self.loading || !has_prev_window)
                                    .tooltip(Tooltip::text("Previous pages"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let prev =
                                            (this.window_start_page - PAGES_PER_WINDOW).max(0);
                                        this.show_page_window(prev, window, cx);
                                    })),
                            )
                            .child(
                                Label::new(format!(
                                    "Pages {}–{} / {}",
                                    self.window_start_page + 1,
                                    window_end_page.max(self.window_start_page + 1),
                                    self.total_pages
                                ))
                                .size(LabelSize::Small),
                            )
                            .child(
                                IconButton::new("next-window", IconName::ChevronRight)
                                    .icon_size(IconSize::Small)
                                    .disabled(self.loading || !has_next_window)
                                    .tooltip(Tooltip::text("Next pages"))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let next = this.window_start_page + PAGES_PER_WINDOW;
                                        this.show_page_window(next, window, cx);
                                    })),
                            )
                        })
                        .when(
                            self.total_pages > 0 && self.total_pages <= PAGES_PER_WINDOW,
                            |bar| {
                                let label = if self.total_pages == 1 {
                                    "1 page".to_string()
                                } else {
                                    format!("{} pages", self.total_pages)
                                };
                                bar.child(
                                    Label::new(label).size(LabelSize::Small).color(Color::Muted),
                                )
                            },
                        )
                        .child(
                            IconButton::new("zoom-out", IconName::Dash)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Zoom Out (Ctrl+-)"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_zoom(this.zoom / 1.2, window, cx);
                                })),
                        )
                        .child(
                            Button::new("zoom-reset", format!("{:.0}%", self.zoom * 100.0))
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .tooltip(Tooltip::text("Reset Zoom (Ctrl+0)"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_zoom(1.0, window, cx);
                                })),
                        )
                        .child(
                            IconButton::new("zoom-in", IconName::Plus)
                                .icon_size(IconSize::Small)
                                .tooltip(Tooltip::text("Zoom In (Ctrl+=)"))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.set_zoom(this.zoom * 1.2, window, cx);
                                })),
                        )
                    })
                    .when(
                        self.kind == ViewerKind::Spreadsheet
                            && self.spreadsheet_mode == SpreadsheetMode::Table,
                        |bar| {
                            if let Some(sheet) = self
                                .spreadsheet
                                .as_ref()
                                .and_then(|s| s.sheets.get(self.active_sheet))
                            {
                                let total_rows = sheet.rows.len();
                                let total_row_pages =
                                    total_rows.div_ceil(SPREADSHEET_ROWS_PER_PAGE).max(1);
                                let start_row =
                                    self.spreadsheet_row_page * SPREADSHEET_ROWS_PER_PAGE;
                                let end_row =
                                    (start_row + SPREADSHEET_ROWS_PER_PAGE).min(total_rows);
                                bar.child(
                                    Label::new(format!(
                                        "{} rows × {} cols",
                                        total_rows, sheet.col_count
                                    ))
                                    .size(LabelSize::Small)
                                    .color(Color::Muted),
                                )
                                .when(total_row_pages > 1, |bar| {
                                    bar.child(
                                        IconButton::new("rows-prev", IconName::ChevronLeft)
                                            .icon_size(IconSize::Small)
                                            .disabled(self.spreadsheet_row_page == 0)
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.spreadsheet_row_page =
                                                    this.spreadsheet_row_page.saturating_sub(1);
                                                cx.notify();
                                            })),
                                    )
                                    .child(
                                        Label::new(format!("Rows {}–{}", start_row + 1, end_row))
                                            .size(LabelSize::Small),
                                    )
                                    .child(
                                        IconButton::new("rows-next", IconName::ChevronRight)
                                            .icon_size(IconSize::Small)
                                            .disabled(
                                                self.spreadsheet_row_page + 1 >= total_row_pages,
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.spreadsheet_row_page += 1;
                                                cx.notify();
                                            })),
                                    )
                                })
                                .when_some(
                                    self.copied_notice.clone(),
                                    |bar, notice| {
                                        bar.child(
                                            Label::new(notice)
                                                .size(LabelSize::Small)
                                                .color(Color::Success),
                                        )
                                    },
                                )
                            } else {
                                bar
                            }
                        },
                    )
                    .when(self.kind == ViewerKind::Spreadsheet, |bar| {
                        let next_label = match self.spreadsheet_mode {
                            SpreadsheetMode::Table => "PDF Layout",
                            SpreadsheetMode::Pdf => "Table View",
                        };
                        bar.child(
                            Button::new("toggle-spreadsheet-mode", next_label)
                                .style(ButtonStyle::Subtle)
                                .label_size(LabelSize::Small)
                                .disabled(self.loading)
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.spreadsheet_mode = match this.spreadsheet_mode {
                                        SpreadsheetMode::Table => SpreadsheetMode::Pdf,
                                        SpreadsheetMode::Pdf => SpreadsheetMode::Table,
                                    };
                                    this.reload(window, cx);
                                })),
                        )
                    })
                    .when(self.kind == ViewerKind::Media, |bar| {
                        bar.child(
                            Label::new("Media preview")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        )
                    }),
            )
            .child(
                h_flex()
                    .gap_1()
                    .child(
                        IconButton::new("reload-document", IconName::RotateCcw)
                            .icon_size(IconSize::Small)
                            .disabled(self.loading)
                            .tooltip(Tooltip::text("Reload from disk"))
                            .on_click(cx.listener(|this, _, window, cx| this.reload(window, cx))),
                    )
                    .child(
                        Button::new("open-external", "Open App")
                            .end_icon(Icon::new(IconName::ArrowUpRight).size(IconSize::XSmall))
                            .style(ButtonStyle::Subtle)
                            .label_size(LabelSize::Small)
                            .tooltip(Tooltip::text("Open in default system application"))
                            .on_click(cx.listener(|this, _, _, cx| this.open_externally(cx))),
                    )
                    .child(
                        IconButton::new("reveal-explorer", IconName::FolderOpen)
                            .icon_size(IconSize::Small)
                            .tooltip(Tooltip::text("Reveal in Explorer"))
                            .on_click(cx.listener(|this, _, _, cx| this.reveal_in_explorer(cx))),
                    ),
            )
    }

    fn render_pdf_body(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("document-pages")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .p_4()
            .on_scroll(cx.listener(Self::handle_scroll))
            .child(v_flex().w_full().items_center().gap_5().children(
                self.rendered_pages.iter().map(|page| {
                    let aspect = if page.width > 0 {
                        page.height as f32 / page.width as f32
                    } else {
                        1.414
                    };
                    let display_w = BASE_PAGE_DISPLAY_WIDTH * self.zoom;
                    let display_h = display_w * aspect;
                    v_flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .border_1()
                                .border_color(cx.theme().colors().border)
                                .bg(gpui::white())
                                .shadow_md()
                                .child(img(page.image.clone()).w(px(display_w)).h(px(display_h))),
                        )
                        .child(
                            Label::new(format!("Page {} / {}", page.page_index + 1, page.pages))
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        )
                }),
            ))
    }

    fn render_spreadsheet_body(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(spreadsheet) = self.spreadsheet.as_ref() else {
            return v_flex().flex_1().into_any_element();
        };

        let sheet_tabs = h_flex()
            .id("sheet-tabs")
            .w_full()
            .gap_1()
            .px_3()
            .py_1()
            .border_b_1()
            .border_color(cx.theme().colors().border_variant)
            .bg(cx.theme().colors().tab_bar_background)
            .overflow_x_scroll()
            .children(spreadsheet.sheets.iter().enumerate().map(|(index, sheet)| {
                let active = index == self.active_sheet;
                Button::new(("sheet-tab", index), sheet.name.clone())
                    .style(if active {
                        ButtonStyle::Filled
                    } else {
                        ButtonStyle::Subtle
                    })
                    .label_size(LabelSize::Small)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.active_sheet = index;
                        this.spreadsheet_row_page = 0;
                        cx.notify();
                    }))
            }));

        let Some(sheet) = spreadsheet.sheets.get(self.active_sheet) else {
            return v_flex()
                .flex_1()
                .child(sheet_tabs)
                .child(
                    div()
                        .p_4()
                        .child(Label::new("Workbook has no sheets").color(Color::Muted)),
                )
                .into_any_element();
        };

        let col_count = sheet.col_count.max(1);
        let start_row = self.spreadsheet_row_page * SPREADSHEET_ROWS_PER_PAGE;
        let end_row = (start_row + SPREADSHEET_ROWS_PER_PAGE).min(sheet.rows.len());
        let border_color = cx.theme().colors().border_variant;
        let header_bg = cx.theme().colors().elevated_surface_background;
        let stripe_bg = cx.theme().colors().surface_background;

        let header_row = h_flex()
            .border_b_1()
            .border_color(cx.theme().colors().border)
            .bg(header_bg)
            .child(
                div()
                    .w(px(52.0))
                    .flex_shrink_0()
                    .px_2()
                    .py_1()
                    .border_r_1()
                    .border_color(border_color)
                    .child(Label::new("#").size(LabelSize::XSmall).color(Color::Muted)),
            )
            .children((0..col_count).map(|col_idx| {
                div()
                    .w(px(150.0))
                    .flex_shrink_0()
                    .px_2()
                    .py_1()
                    .border_r_1()
                    .border_color(border_color)
                    .child(
                        Label::new(excel_column_name(col_idx))
                            .size(LabelSize::XSmall)
                            .color(Color::Muted),
                    )
            }));

        let data_rows = (start_row..end_row).map(|row_idx| {
            let row = &sheet.rows[row_idx];
            let is_alt = row_idx % 2 == 1;
            let row_el = h_flex()
                .border_b_1()
                .border_color(border_color)
                .when(is_alt, |el| el.bg(stripe_bg))
                .child(
                    div()
                        .w(px(52.0))
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .border_r_1()
                        .border_color(border_color)
                        .bg(header_bg)
                        .child(
                            Label::new((row_idx + 1).to_string())
                                .size(LabelSize::XSmall)
                                .color(Color::Muted),
                        ),
                )
                .children((0..col_count).map(|col_idx| {
                    let cell_text = row.get(col_idx).cloned().unwrap_or_default();
                    let cell_for_copy = cell_text.clone();
                    let display = if cell_text.is_empty() {
                        " ".to_string()
                    } else {
                        cell_text
                    };
                    div()
                        .id(("cell", row_idx * 1024 + col_idx))
                        .w(px(150.0))
                        .flex_shrink_0()
                        .px_2()
                        .py_1()
                        .border_r_1()
                        .border_color(border_color)
                        .overflow_hidden()
                        .cursor_pointer()
                        .hover(|s| s.bg(cx.theme().colors().element_hover))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.copy_cell(cell_for_copy.clone(), window, cx);
                        }))
                        .child(
                            Label::new(display)
                                .size(LabelSize::Small)
                                .single_line()
                                .truncate(),
                        )
                }));
            row_el
        });

        v_flex()
            .flex_1()
            .min_h_0()
            .child(sheet_tabs)
            .child(
                div()
                    .id("spreadsheet-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_scroll()
                    .child(v_flex().child(header_row).children(data_rows)),
            )
            .into_any_element()
    }

    fn render_media_body(&mut self, cx: &mut Context<Self>) -> impl IntoElement {
        let path_str = self.item.read(cx).local_path.to_string_lossy().into_owned();
        let file_name = self
            .item
            .read(cx)
            .local_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();

        let Some(media) = self.media.as_ref() else {
            return v_flex().flex_1().into_any_element();
        };

        let kind_badge = if media.is_video { "VIDEO" } else { "AUDIO" };
        let icon = if media.is_video {
            IconName::PlayFilled
        } else {
            IconName::AudioOn
        };

        div()
            .id("media-preview-scroll")
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .p_6()
            .child(
                v_flex()
                    .size_full()
                    .items_center()
                    .justify_center()
                    .gap_4()
                    .child(
                        v_flex()
                            .max_w(px(640.0))
                            .w_full()
                            .p_6()
                            .gap_4()
                            .rounded_lg()
                            .border_1()
                            .border_color(cx.theme().colors().border)
                            .bg(cx.theme().colors().elevated_surface_background)
                            .items_center()
                            .when_some(media.thumbnail.as_ref(), |card, thumb| {
                                let aspect = if media.thumb_width > 0 {
                                    media.thumb_height as f32 / media.thumb_width as f32
                                } else {
                                    9.0 / 16.0
                                };
                                let w = 520.0_f32;
                                let h = (w * aspect).clamp(120.0, 360.0);
                                card.child(
                                    div()
                                        .rounded_md()
                                        .overflow_hidden()
                                        .border_1()
                                        .border_color(cx.theme().colors().border)
                                        .child(img(thumb.clone()).w(px(w)).h(px(h))),
                                )
                            })
                            .when(media.thumbnail.is_none(), |card| {
                                card.child(
                                    div()
                                        .p_4()
                                        .rounded_full()
                                        .bg(cx.theme().colors().surface_background)
                                        .child(
                                            Icon::new(icon)
                                                .size(IconSize::XLarge)
                                                .color(Color::Accent),
                                        ),
                                )
                            })
                            .child(
                                v_flex()
                                    .items_center()
                                    .gap_1()
                                    .child(Label::new(file_name).size(LabelSize::Large))
                                    .child(
                                        Label::new(format!(
                                            "{} • {} • {}",
                                            kind_badge,
                                            media.extension.to_uppercase(),
                                            format_file_size(media.file_size_bytes)
                                        ))
                                        .size(LabelSize::Small)
                                        .color(Color::Muted),
                                    )
                                    .child(
                                        Label::new(path_str)
                                            .size(LabelSize::XSmall)
                                            .color(Color::Muted),
                                    ),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .pt_2()
                                    .child(
                                        Button::new("play-media-system", "Open in Default Player")
                                            .style(ButtonStyle::Filled)
                                            .start_icon(
                                                Icon::new(IconName::PlayOutlined)
                                                    .size(IconSize::Small),
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.open_externally(cx)
                                            })),
                                    )
                                    .child(
                                        Button::new("reveal-media-explorer", "Reveal in Explorer")
                                            .style(ButtonStyle::Subtle)
                                            .start_icon(
                                                Icon::new(IconName::FolderOpen)
                                                    .size(IconSize::Small),
                                            )
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.reveal_in_explorer(cx)
                                            })),
                                    ),
                            ),
                    ),
            )
            .into_any_element()
    }
}

impl Render for DocumentView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .size_full()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::handle_key_down))
            .bg(cx.theme().colors().editor_background)
            .child(self.render_toolbar(cx))
            .when(self.loading, |view| {
                view.child(
                    h_flex()
                        .px_3()
                        .py_1()
                        .bg(cx.theme().colors().surface_background)
                        .border_b_1()
                        .border_color(cx.theme().colors().border_variant)
                        .child(
                            Label::new("Loading preview…")
                                .size(LabelSize::Small)
                                .color(Color::Muted),
                        ),
                )
            })
            .when_some(self.error.clone(), |view, error| {
                view.child(
                    div()
                        .p_4()
                        .bg(cx.theme().status().error_background)
                        .border_b_1()
                        .border_color(cx.theme().status().error_border)
                        .child(Label::new(error).color(Color::Error)),
                )
            })
            .child(match self.kind {
                ViewerKind::Media => self.render_media_body(cx).into_any_element(),
                ViewerKind::Spreadsheet if self.spreadsheet_mode == SpreadsheetMode::Table => {
                    self.render_spreadsheet_body(cx).into_any_element()
                }
                ViewerKind::Document | ViewerKind::Spreadsheet => {
                    self.render_pdf_body(cx).into_any_element()
                }
            })
    }
}

fn excel_column_name(mut index: usize) -> String {
    let mut name = String::new();
    loop {
        let rem = index % 26;
        name.push((b'A' + rem as u8) as char);
        if index < 26 {
            break;
        }
        index = index / 26 - 1;
    }
    name.chars().rev().collect()
}

fn format_file_size(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.1} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{} B", bytes)
    }
}

fn format_cell(cell: &Data) -> String {
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Float(f) => {
            if f.fract().abs() < 1e-9 && f.abs() < 1e15 {
                format!("{:.0}", f)
            } else {
                format!("{f}")
            }
        }
        Data::Int(i) => i.to_string(),
        Data::Bool(b) => if *b { "TRUE" } else { "FALSE" }.to_string(),
        Data::DateTime(dt) => format!("{dt}"),
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("#{e:?}"),
    }
}

fn load_spreadsheet(source: &Path) -> Result<LoadedSpreadsheet> {
    let mut workbook = open_workbook_auto(source)
        .with_context(|| format!("Could not read spreadsheet {}", source.display()))?;
    let sheet_names = workbook.sheet_names();
    let mut sheets = Vec::with_capacity(sheet_names.len());
    for name in sheet_names {
        let mut rows = Vec::new();
        let mut col_count = 0usize;
        if let Ok(range) = workbook.worksheet_range(&name) {
            for row in range.rows() {
                let mut formatted: Vec<String> = row.iter().map(format_cell).collect();
                while formatted.last().is_some_and(|s| s.is_empty()) {
                    formatted.pop();
                }
                col_count = col_count.max(formatted.len());
                rows.push(formatted);
            }
            while rows.last().is_some_and(|r| r.is_empty()) {
                rows.pop();
            }
        }
        sheets.push(SpreadsheetSheet {
            name,
            rows,
            col_count,
        });
    }
    Ok(LoadedSpreadsheet { sheets })
}

fn load_media_info(source: &Path) -> Result<MediaPreviewInfo> {
    let metadata = std::fs::metadata(source)
        .with_context(|| format!("Could not inspect {}", source.display()))?;
    let extension = source
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let is_video = matches!(
        extension.as_str(),
        "mp4" | "webm" | "mov" | "mkv" | "avi" | "wmv" | "m4v"
    );
    let (thumbnail, thumb_width, thumb_height) = if is_video {
        extract_video_thumbnail(source).unwrap_or((None, 0, 0))
    } else {
        (None, 0, 0)
    };
    Ok(MediaPreviewInfo {
        is_video,
        extension,
        file_size_bytes: metadata.len(),
        thumbnail,
        thumb_width,
        thumb_height,
    })
}

fn extract_video_thumbnail(source: &Path) -> Result<(Option<Arc<RenderImage>>, u32, u32)> {
    let directory = tempfile::Builder::new().prefix("zed-media-").tempdir()?;
    let output = directory.path().join("thumb.png");
    let status = new_std_command("ffmpeg")
        .args(["-y", "-ss", "00:00:01", "-i"])
        .arg(source)
        .args(["-vframes", "1", "-vf", "scale=640:-1"])
        .arg(&output)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    let Ok(status) = status else {
        return Ok((None, 0, 0));
    };
    if !status.success() || !output.is_file() {
        return Ok((None, 0, 0));
    }
    let decoded = image::open(&output)?.to_rgba8();
    let width = decoded.width();
    let height = decoded.height();
    let mut pixels = decoded.into_raw();
    for pixel in pixels.chunks_exact_mut(4) {
        pixel.swap(0, 2);
    }
    let buffer = RgbaImage::from_raw(width, height, pixels).context("Invalid thumbnail bitmap")?;
    Ok((
        Some(Arc::new(RenderImage::new(vec![Frame::new(buffer)]))),
        width,
        height,
    ))
}

fn pdfium() -> Result<&'static Pdfium> {
    static PDFIUM: OnceLock<std::result::Result<Pdfium, String>> = OnceLock::new();
    PDFIUM
        .get_or_init(|| {
            let library = std::env::var_os("ZED_PDFIUM_LIBRARY")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::current_exe().ok().and_then(|path| {
                        path.parent()
                            .map(|path| Pdfium::pdfium_platform_library_name_at_path(path))
                    })
                });
            let result = library
                .context("Cannot find the Zed executable directory")
                .and_then(|path| {
                    Pdfium::bind_to_library(path)
                        .map(Pdfium::new)
                        .context("PDF renderer is missing. Run script/setup-chdck-preview.ps1 or set ZED_PDFIUM_LIBRARY to pdfium.dll")
                });
            result.map_err(|error| format!("{error:#}"))
        })
        .as_ref()
        .map_err(|error| anyhow!(error.clone()))
}

fn target_width_for_zoom(zoom: f32) -> i32 {
    (1150.0 * zoom).round().clamp(700.0, 2400.0) as i32
}

fn render_page_window(
    document: &PreparedDocument,
    start_page: i32,
    count: i32,
    zoom: f32,
) -> Result<RenderedWindow> {
    let pdf = pdfium()?.load_pdf_from_file(&document.pdf_path, None)?;
    let total_pages = pdf.pages().len();
    ensure!(total_pages > 0, "This document contains no pages");
    ensure!(
        start_page >= 0 && start_page < total_pages,
        "Page index {} out of range (total {})",
        start_page,
        total_pages
    );
    let end_page = (start_page + count).min(total_pages);
    let target_width = target_width_for_zoom(zoom);
    let max_height = (target_width as f32 * 1.8).round() as i32;
    let config = PdfRenderConfig::new()
        .set_target_width(target_width)
        .set_maximum_height(max_height);

    let mut pages = Vec::with_capacity((end_page - start_page) as usize);
    for page_index in start_page..end_page {
        let pdf_page = pdf.pages().get(page_index)?;
        let bitmap = pdf_page.render_with_config(&config)?;
        let width = u32::try_from(bitmap.width())?;
        let height = u32::try_from(bitmap.height())?;
        let mut pixels = bitmap.as_rgba_bytes();
        for pixel in pixels.chunks_exact_mut(4) {
            pixel.swap(0, 2);
        }
        let buffer = RgbaImage::from_raw(width, height, pixels).context("Invalid PDF bitmap")?;
        let image = Arc::new(RenderImage::new(vec![Frame::new(buffer)]));
        pages.push(PageImage {
            page_index,
            image,
            width,
            height,
            pages: total_pages,
        });
    }

    Ok(RenderedWindow { total_pages, pages })
}

#[cfg(test)]
fn render_page(document: &PreparedDocument, page: i32) -> Result<PageImage> {
    let mut window = render_page_window(document, page, 1, 1.0)?;
    window.pages.pop().context("No page rendered from document")
}

fn prepare_document(source: &Path) -> Result<PreparedDocument> {
    let directory = tempfile::Builder::new().prefix("zed-document-").tempdir()?;
    let extension = source
        .extension()
        .and_then(|extension| extension.to_str())
        .context("Missing document extension")?
        .to_ascii_lowercase();
    let input = directory.path().join(format!("document.{extension}"));
    std::fs::copy(source, &input)
        .with_context(|| format!("Could not read {}", source.display()))?;
    let pdf_path = directory.path().join("document.pdf");
    if extension != "pdf" {
        let program = libreoffice().context(
            "Office document preview requires LibreOffice. Install LibreOffice or set ZED_LIBREOFFICE to the soffice executable",
        )?;
        let profile = directory.path().join("profile");
        std::fs::create_dir(&profile)?;
        std::fs::write(
            profile.join("registrymodifications.xcu"),
            r#"<?xml version="1.0" encoding="UTF-8"?><oor:items xmlns:oor="http://openoffice.org/2001/registry"><item oor:path="/org.openoffice.Office.Common/Security/Scripting"><prop oor:name="MacroSecurityLevel" oor:op="fuse"><value>3</value></prop></item></oor:items>"#,
        )?;
        let profile_url = url::Url::from_directory_path(&profile)
            .map_err(|_| anyhow!("Invalid conversion profile path"))?;
        let log_path = directory.path().join("conversion.log");
        let stdout_log = File::create(&log_path)?;
        let stderr_log = stdout_log.try_clone()?;
        let mut child = new_std_command(program)
            .arg(format!("-env:UserInstallation={profile_url}"))
            .args([
                "--headless",
                "--nologo",
                "--nodefault",
                "--norestore",
                "--convert-to",
                "pdf",
                "--outdir",
            ])
            .arg(directory.path())
            .arg(&input)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_log))
            .stderr(Stdio::from(stderr_log))
            .spawn()
            .context("Could not start document conversion")?;
        let start = Instant::now();
        loop {
            if let Some(status) = child.try_wait()? {
                if !status.success() {
                    let details = read_conversion_log(&log_path);
                    bail!("LibreOffice could not convert this document ({status}){details}");
                }
                break;
            }
            if start.elapsed() > Duration::from_secs(120) {
                child
                    .kill()
                    .context("Could not stop timed-out document conversion")?;
                child.wait()?;
                bail!("Document conversion timed out after two minutes");
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !pdf_path.is_file() {
            let details = read_conversion_log(&log_path);
            bail!(
                "LibreOffice produced no PDF. The file may be encrypted, damaged, or unsupported{details}"
            );
        }
    }
    Ok(PreparedDocument {
        _directory: directory,
        pdf_path,
    })
}

fn read_conversion_log(log_path: &Path) -> String {
    let Ok(content) = std::fs::read_to_string(log_path) else {
        return String::new();
    };
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let tail: Vec<&str> = trimmed.lines().rev().take(4).collect();
    let snippet = tail.into_iter().rev().collect::<Vec<_>>().join(" | ");
    format!(": {snippet}")
}

fn libreoffice() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("ZED_LIBREOFFICE") {
        return Some(path.into());
    }
    #[cfg(target_os = "windows")]
    for variable in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(directory) = std::env::var_os(variable) {
            let path = PathBuf::from(directory).join("LibreOffice/program/soffice.com");
            if path.is_file() {
                return Some(path);
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        let path = PathBuf::from("/Applications/LibreOffice.app/Contents/MacOS/soffice");
        if path.is_file() {
            return Some(path);
        }
    }
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|path| {
                path.join(if cfg!(target_os = "windows") {
                    "soffice.com"
                } else {
                    "libreoffice"
                })
            })
            .find(|path| path.is_file())
    })
}

pub fn init(cx: &mut App) {
    workspace::register_project_item::<DocumentView>(cx);
    workspace::register_serializable_item::<DocumentView>(cx);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn excel_column_names_match_spreadsheet_convention() {
        assert_eq!(excel_column_name(0), "A");
        assert_eq!(excel_column_name(25), "Z");
        assert_eq!(excel_column_name(26), "AA");
        assert_eq!(excel_column_name(27), "AB");
        assert_eq!(excel_column_name(701), "ZZ");
        assert_eq!(excel_column_name(702), "AAA");
    }

    #[test]
    fn native_spreadsheet_preview_reads_xlsx_without_modifying_source() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("таблица с пробелами.xlsx");
        let content = include_bytes!("../test_data/preview.xlsx");
        std::fs::write(&source, content)?;
        let loaded = load_spreadsheet(&source)?;
        assert!(!loaded.sheets.is_empty());
        assert!(!loaded.sheets[0].rows.is_empty());
        assert_eq!(std::fs::read(&source)?, content);
        Ok(())
    }

    #[test]
    fn pdf_preview_uses_a_temporary_copy() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("документ с пробелами.PDF");
        let content = b"%PDF-1.7\npreview fixture";
        std::fs::write(&source, content)?;
        let preview = prepare_document(&source)?;
        let preview_path = preview.pdf_path.clone();
        assert_ne!(preview_path, source);
        assert_eq!(std::fs::read(&preview_path)?, content);
        drop(preview);
        assert!(!preview_path.exists());
        assert_eq!(std::fs::read(source)?, content);
        Ok(())
    }

    #[test]
    #[ignore = "requires the Pdfium runtime; set ZED_PDFIUM_LIBRARY"]
    fn render_pdf_pages_and_reject_invalid_pages() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("preview.pdf");
        let mut document = pdfium()?.create_new_pdf()?;
        document
            .pages_mut()
            .create_page_at_end(PdfPagePaperSize::a4())?;
        document
            .pages_mut()
            .create_page_at_end(PdfPagePaperSize::a4())?;
        document.save_to_file(&source)?;
        let preview = prepare_document(&source)?;
        let window = render_page_window(&preview, 0, PAGES_PER_WINDOW, 1.0)?;
        assert_eq!(window.total_pages, 2);
        assert_eq!(window.pages.len(), 2);
        for page in &window.pages {
            assert!(page.width > 0 && page.width <= 1200);
            assert!(page.height > 0);
        }
        assert!(render_page(&preview, 2).is_err());
        std::fs::write(&preview.pdf_path, b"invalid PDF")?;
        assert!(render_page(&preview, 0).is_err());
        Ok(())
    }

    #[test]
    #[ignore = "requires LibreOffice and the Pdfium runtime"]
    fn render_office_documents_without_changing_the_source() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let fixtures: [(&str, &[u8]); 2] = [
            (
                "документ с пробелами.docx",
                include_bytes!("../test_data/preview.docx"),
            ),
            (
                "таблица с пробелами.xlsx",
                include_bytes!("../test_data/preview.xlsx"),
            ),
        ];
        for (name, content) in fixtures {
            let source = directory.path().join(name);
            std::fs::write(&source, content)?;
            let preview = prepare_document(&source)?;
            let page = render_page(&preview, 0)?;
            assert!(page.pages > 0);
            assert!(page.width > 0 && page.height > 0);
            assert_eq!(std::fs::read(&source)?, content);
        }
        Ok(())
    }
}

impl SerializableItem for DocumentView {
    fn serialized_item_kind() -> &'static str {
        "DocumentView"
    }

    fn deserialize(
        project: Entity<Project>,
        _: WeakEntity<Workspace>,
        workspace_id: WorkspaceId,
        item_id: ItemId,
        window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Entity<Self>>> {
        let database = persistence::DocumentViewerDb::global(cx);
        window.spawn(cx, async move |cx| {
            let path = database
                .get_document_path(item_id, workspace_id)?
                .context("No saved document path")?;
            let (worktree, path) = project
                .update(cx, |project, cx| {
                    project.find_or_create_worktree(path, false, cx)
                })
                .await?;
            let worktree_id = worktree.read_with(cx, |worktree, _| worktree.id());
            let path = ProjectPath { worktree_id, path };
            let open = cx
                .update(|_, cx| {
                    <DocumentItem as project::ProjectItem>::try_open(&project, &path, cx)
                })?
                .context("Unsupported document type")?;
            let item = open.await?;
            cx.update(|window, cx| {
                cx.new(|cx| Self::for_project_item(project, None, item, window, cx))
            })
        })
    }

    fn serialize(
        &mut self,
        workspace: &mut Workspace,
        item_id: ItemId,
        _: bool,
        cx: &mut Context<Self>,
    ) -> Option<Task<Result<()>>> {
        let workspace_id = workspace.database_id()?;
        let path = workspace
            .project()
            .read(cx)
            .absolute_path(&self.item.read(cx).path, cx)?;
        let database = persistence::DocumentViewerDb::global(cx);
        Some(cx.background_spawn(async move {
            database
                .save_document_path(item_id, workspace_id, path)
                .await
        }))
    }

    fn cleanup(
        workspace_id: WorkspaceId,
        alive_items: Vec<ItemId>,
        _: &mut Window,
        cx: &mut App,
    ) -> Task<Result<()>> {
        let database = persistence::DocumentViewerDb::global(cx);
        delete_unloaded_items(alive_items, workspace_id, "document_viewers", &database, cx)
    }

    fn should_serialize(&self, _: &()) -> bool {
        false
    }
}

mod persistence {
    use db::{
        query,
        sqlez::{domain::Domain, thread_safe_connection::ThreadSafeConnection},
        sqlez_macros::sql,
    };
    use std::path::PathBuf;
    use workspace::{ItemId, WorkspaceDb, WorkspaceId};

    pub struct DocumentViewerDb(ThreadSafeConnection);

    impl Domain for DocumentViewerDb {
        const NAME: &str = stringify!(DocumentViewerDb);
        const MIGRATIONS: &[&str] = &[sql!(
            CREATE TABLE document_viewers (
                workspace_id INTEGER,
                item_id INTEGER UNIQUE,
                document_path BLOB,
                PRIMARY KEY(workspace_id, item_id),
                FOREIGN KEY(workspace_id) REFERENCES workspaces(workspace_id) ON DELETE CASCADE
            ) STRICT;
        )];
    }

    db::static_connection!(DocumentViewerDb, [WorkspaceDb]);

    impl DocumentViewerDb {
        query! {
            pub async fn save_document_path(item_id: ItemId, workspace_id: WorkspaceId, document_path: PathBuf) -> Result<()> {
                INSERT OR REPLACE INTO document_viewers(item_id, workspace_id, document_path) VALUES (?, ?, ?)
            }
        }
        query! {
            pub fn get_document_path(item_id: ItemId, workspace_id: WorkspaceId) -> Result<Option<PathBuf>> {
                SELECT document_path FROM document_viewers WHERE item_id = ? AND workspace_id = ?
            }
        }
    }
}
