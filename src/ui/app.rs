use std::borrow::Cow;
use std::io::stdout;
use std::time::{Duration, Instant};

use chrono::{DateTime, Local};
use color_eyre::eyre::Result;
use colored::{ColoredString, Colorize};
use crossterm::event::{Event, EventStream, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use futures::StreamExt;
use ratatui::layout::{Constraint, Layout};
use ratatui::prelude::CrosstermBackend;
use ratatui::widgets::{Block, Padding};
use ratatui::{DefaultTerminal, Frame, Terminal, TerminalOptions, Viewport, backend::TestBackend};
use tokio::sync::mpsc;

use crate::analytics::{AnalyticsSnapshot, build_snapshot};
use crate::cache::models_cache::{PricingCatalog, refresh_remote_models};
use crate::db::models::{AppData, InputOptions};
use crate::db::queries::load_app_data;
use crate::ui::export::render_share_card;
use crate::ui::models::MAX_QUERY_LEN;
use crate::ui::models::{SearchState, render_models, render_providers};
use crate::ui::overview::render_overview;
use crate::ui::theme::{Theme, ThemeKind};
use crate::ui::widgets::common::{CONTENT_WIDTH, left_aligned_content, segment_span};
use crate::utils::formatting::format_price_summary;
use crate::utils::pricing::ZeroCostBehavior;
use crate::utils::time::TimeRange;

const VIEWPORT_HEIGHT: u16 = 23;
const STATUS_TTL: Duration = Duration::from_secs(1);
const TICK_TIME_MS: u16 = 200;
const AUTO_REFRESH_INTERVAL: Duration = Duration::from_secs(30);

#[derive(Clone, Debug)]
struct StatusMessage {
    text: String,
    expires_at: Option<Instant>,
}

#[derive(Debug)]
struct ClipboardJob {
    buffer: ratatui::buffer::Buffer,
    theme: Theme,
    summary: String,
}

#[derive(Debug)]
struct ClipboardUpdate {
    message: String,
}

#[derive(Debug)]
struct DataRefreshUpdate {
    result: std::result::Result<AppData, String>,
    refreshed_at: DateTime<Local>,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Page {
    #[default]
    Overview,
    Models,
    Providers,
}

impl Page {
    pub fn next(self) -> Self {
        match self {
            Self::Overview => Self::Models,
            Self::Models => Self::Providers,
            Self::Providers => Self::Overview,
        }
    }

    pub fn previous(self) -> Self {
        match self {
            Self::Overview => Self::Providers,
            Self::Models => Self::Overview,
            Self::Providers => Self::Models,
        }
    }
}

pub struct App {
    pub input_options: InputOptions,
    pub data: AppData,
    pub pricing: PricingCatalog,
    pub snapshot: AnalyticsSnapshot,
    pub page: Page,
    pub range: TimeRange,
    pub theme: Theme,
    pub zero_cost_behavior: ZeroCostBehavior,
    pub should_quit: bool,
    status_message: Option<StatusMessage>,
    pub focused_model_index: usize,
    pub focused_provider_index: usize,
    pub search: Option<SearchState>,
    pricing_updates: mpsc::UnboundedReceiver<Result<PricingCatalog>>,
    clipboard_sender: mpsc::UnboundedSender<ClipboardUpdate>,
    clipboard_updates: mpsc::UnboundedReceiver<ClipboardUpdate>,
    copy_in_progress: bool,
    data_refresh_sender: mpsc::UnboundedSender<DataRefreshUpdate>,
    data_refresh_updates: mpsc::UnboundedReceiver<DataRefreshUpdate>,
    refresh_in_progress: bool,
}

impl App {
    pub fn new(
        input_options: InputOptions,
        data: AppData,
        pricing: PricingCatalog,
        theme: Theme,
        zero_cost_behavior: ZeroCostBehavior,
    ) -> Self {
        let snapshot = build_snapshot(&data, &pricing, TimeRange::All, zero_cost_behavior);
        let (sender, receiver) = mpsc::unbounded_channel();
        let (clipboard_sender, clipboard_updates) = mpsc::unbounded_channel();
        let (data_refresh_sender, data_refresh_updates) = mpsc::unbounded_channel();
        if pricing.refresh_needed {
            let cache_path = pricing.cache_path.clone();
            tokio::spawn(refresh_remote_models(cache_path, sender));
        }

        let mut app = Self {
            input_options,
            data,
            pricing,
            snapshot,
            page: Page::Overview,
            range: TimeRange::All,
            theme,
            zero_cost_behavior,
            should_quit: false,
            status_message: None,
            focused_model_index: 0,
            focused_provider_index: 0,
            search: None,
            pricing_updates: receiver,
            clipboard_sender,
            clipboard_updates,
            copy_in_progress: false,
            data_refresh_sender,
            data_refresh_updates,
            refresh_in_progress: false,
        };

        let notices = [
            app.data.import_stats.summary(),
            app.pricing.load_notice.clone(),
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
        if !notices.is_empty() {
            app.set_status(notices.join(" | "));
        }

        app
    }

    pub async fn run(mut self) -> Result<()> {
        let mut terminal = Self::init_with_options(TerminalOptions {
            viewport: Viewport::Inline(VIEWPORT_HEIGHT),
        })?;
        let app_result = self.run_loop(&mut terminal).await;
        Self::restore(&mut terminal)?;
        app_result
    }

    /// 为什么 ratatui::restore 的 panic hook 默认行为有个 LeaveAlternateScreen ……
    fn init_with_options(options: TerminalOptions) -> Result<DefaultTerminal> {
        let hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            eprintln!("\r\n");
            if let Err(err) = crossterm::terminal::disable_raw_mode() {
                eprintln!("Failed to disable raw mode: {err}");
            }
            hook(info);
        }));
        crossterm::terminal::enable_raw_mode()?;
        let backend = CrosstermBackend::new(stdout());
        let terminal = Terminal::with_options(backend, options)?;
        Ok(terminal)
    }

    /// 默认的 ratatui::restore 在 Inline Viewport 下有错误的行为，
    /// 此处重置终端以确保光标和输入状态正确恢复
    fn restore(terminal: &mut DefaultTerminal) -> Result<()> {
        terminal.clear()?;
        crossterm::terminal::disable_raw_mode()?;
        Ok(())
    }

    async fn run_loop(&mut self, terminal: &mut DefaultTerminal) -> Result<()> {
        let mut event_stream = EventStream::new();
        let mut tick = tokio::time::interval(Duration::from_millis(TICK_TIME_MS as _));
        let mut auto_refresh = tokio::time::interval_at(
            tokio::time::Instant::now() + AUTO_REFRESH_INTERVAL,
            AUTO_REFRESH_INTERVAL,
        );
        auto_refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        while !self.should_quit {
            self.clear_expired_status();
            terminal.draw(|frame| self.render(frame))?;

            tokio::select! {
                Some(event) = event_stream.next() => {
                    let event = event?;
                    if let Event::Key(key) = event && key.kind == KeyEventKind::Press {
                        self.handle_key(key);
                    }
                }
                Some(pricing) = self.pricing_updates.recv() => {
                    if let Ok(pricing) = pricing {
                        self.pricing = pricing;
                        self.recompute();
                        self.set_status("Pricing cache refreshed from models.dev");
                    } else {
                        self.set_status(format!(
                            "Failed to refresh cache from models.dev; {}",
                            self.pricing.refresh_failure_hint()
                        ));
                    }
                }
                Some(update) = self.clipboard_updates.recv() => {
                    self.copy_in_progress = false;
                    self.set_status(update.message);
                }
                Some(update) = self.data_refresh_updates.recv() => {
                    self.apply_data_refresh_result(update.result, update.refreshed_at);
                }
                _ = auto_refresh.tick() => {
                    self.start_data_refresh();
                }
                _ = tick.tick() => {}
            }
        }
        Ok(())
    }

    fn recompute(&mut self) {
        self.snapshot = build_snapshot(
            &self.data,
            &self.pricing,
            self.range,
            self.zero_cost_behavior,
        );
    }

    fn start_data_refresh(&mut self) {
        if self.refresh_in_progress {
            return;
        }

        self.refresh_in_progress = true;
        let sender = self.data_refresh_sender.clone();
        let input_options = self.input_options.clone();
        tokio::task::spawn_blocking(move || {
            let result = load_app_data(&input_options).map_err(|err| format!("{err}"));
            let _ = sender.send(DataRefreshUpdate {
                result,
                refreshed_at: Local::now(),
            });
        });
    }

    fn apply_data_refresh_result(
        &mut self,
        result: std::result::Result<AppData, String>,
        refreshed_at: DateTime<Local>,
    ) {
        self.refresh_in_progress = false;
        match result {
            Ok(data) => self.apply_data_refresh(data, refreshed_at),
            Err(message) => self.set_status(format!("Usage data refresh failed: {message}")),
        }
    }

    fn apply_data_refresh(&mut self, data: AppData, refreshed_at: DateTime<Local>) {
        self.data = data;
        self.recompute();
        self.clamp_focus();
        self.rebuild_search_after_refresh();
        self.set_status(format!(
            "Usage data refreshed at {}",
            refreshed_at.format("%H:%M:%S")
        ));
    }

    fn clamp_focus(&mut self) {
        self.focused_model_index =
            clamp_index(self.focused_model_index, self.snapshot.models.len());
        self.focused_provider_index =
            clamp_index(self.focused_provider_index, self.snapshot.providers.len());
    }

    fn rebuild_search_after_refresh(&mut self) {
        let Some(search) = self.search.take() else {
            return;
        };

        let (ids, focused) = match self.page {
            Page::Models => (
                self.snapshot
                    .models
                    .iter()
                    .map(|row| row.model_id.clone())
                    .collect::<Vec<_>>(),
                self.focused_model_index,
            ),
            Page::Providers => (
                self.snapshot
                    .providers
                    .iter()
                    .map(|row| row.provider_id.clone())
                    .collect::<Vec<_>>(),
                self.focused_provider_index,
            ),
            Page::Overview => return,
        };

        let mut rebuilt = SearchState::new(ids, focused);
        rebuilt.query = search.query;
        rebuilt.update_filter();
        self.search = Some(rebuilt);
    }

    fn render(&self, frame: &mut Frame<'_>) {
        let theme = &self.theme;
        let area = frame.area();
        let vertical = Layout::vertical([
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Min(16),
            Constraint::Length(1),
        ]);

        let [divider, header, spacer, body, footer] =
            vertical.areas(area).map(left_aligned_content);
        let [header, body, footer] = [header, body, footer]
            .map(|area| Block::new().padding(Padding::horizontal(1)).inner(area));

        frame.render_widget(
            ratatui::widgets::Paragraph::new("─".repeat(CONTENT_WIDTH as _))
                .style(theme.muted_style()),
            divider,
        );

        self.render_header(frame, header, theme);
        frame.render_widget(ratatui::widgets::Paragraph::new(""), spacer);

        match self.page {
            Page::Overview => render_overview(frame, body, &self.snapshot, self.range, theme),
            Page::Models => render_models(
                frame,
                body,
                &self.snapshot,
                self.range,
                self.focused_model_index,
                self.search.as_ref(),
                theme,
            ),
            Page::Providers => render_providers(
                frame,
                body,
                &self.snapshot,
                self.range,
                self.focused_provider_index,
                self.search.as_ref(),
                theme,
            ),
        }

        self.render_footer(frame, footer, theme);
    }

    fn render_header(&self, frame: &mut Frame<'_>, area: ratatui::layout::Rect, theme: &Theme) {
        let content = area;
        let line = ratatui::text::Line::from(vec![
            segment_span("Overview", self.page == Page::Overview, theme),
            segment_span("Models", self.page == Page::Models, theme),
            segment_span("Providers", self.page == Page::Providers, theme),
            ratatui::text::Span::raw("  "),
            segment_span("All", self.range == TimeRange::All, theme),
            segment_span("7d", self.range == TimeRange::Last7Days, theme),
            segment_span("30d", self.range == TimeRange::Last30Days, theme),
            segment_span("Today", self.range == TimeRange::Today, theme),
            segment_span("Month", self.range == TimeRange::ThisMonth, theme),
            ratatui::text::Span::raw("  "),
            ratatui::text::Span::styled(format!("{:?}", self.data.source), theme.muted_style()),
        ]);

        frame.render_widget(ratatui::widgets::Paragraph::new(line), content);
    }

    fn render_footer(&self, frame: &mut Frame<'_>, area: ratatui::layout::Rect, theme: &Theme) {
        let status = self
            .status_message
            .as_ref()
            .map(|status| status.text.as_str())
            .unwrap_or("<tab> pages | r range | 1-5 pick | ^S share | auto 30s | q exit");
        frame.render_widget(
            ratatui::widgets::Paragraph::new(status).style(theme.muted_style()),
            area,
        );
    }

    fn handle_key(&mut self, key: KeyEvent) {
        if let Some(ref mut search) = self.search {
            match key.code {
                KeyCode::Esc => self.search = None,
                KeyCode::Enter => {
                    if let Some(&real_idx) = search.filtered_indices.get(search.selected) {
                        match self.page {
                            Page::Models => self.focused_model_index = real_idx,
                            Page::Providers => self.focused_provider_index = real_idx,
                            _ => {}
                        }
                    }
                    self.search = None;
                }
                KeyCode::Backspace if !search.query.is_empty() => {
                    search.query.pop();
                    self.update_search_filter();
                }
                KeyCode::Down if !search.filtered_indices.is_empty() => {
                    let total = search.filtered_indices.len();
                    if search.selected + 1 >= total {
                        search.selected = 0;
                        search.scroll_offset = 0;
                    } else {
                        search.selected += 1;
                        if search.selected >= search.scroll_offset + 5 {
                            search.scroll_offset = search.selected.saturating_sub(4);
                        }
                    }
                }
                KeyCode::Up => {
                    if search.selected == 0 {
                        let total = search.filtered_indices.len();
                        search.selected = total.saturating_sub(1);
                        search.scroll_offset = search.selected.saturating_sub(4);
                    } else {
                        search.selected -= 1;
                        if search.selected < search.scroll_offset {
                            search.scroll_offset = search.selected;
                        }
                    }
                }
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.should_quit = true;
                }
                KeyCode::Char(' ') if search.query.len() < MAX_QUERY_LEN => {
                    search.query.push(' ');
                    self.update_search_filter();
                }
                KeyCode::Char(value)
                    if !value.is_control()
                        && value.is_ascii_graphic()
                        && search.query.len() < MAX_QUERY_LEN =>
                {
                    search.query.push(value);
                    self.update_search_filter();
                }
                _ => {}
            }
            return;
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc => self.should_quit = true,
            KeyCode::Tab | KeyCode::Right | KeyCode::Char('l') => {
                self.search = None;
                self.page = self.page.next();
            }
            KeyCode::Left | KeyCode::Char('h') => {
                self.search = None;
                self.page = self.page.previous();
            }
            KeyCode::Down | KeyCode::Char('j') => self.advance_focused_model(1),
            KeyCode::Up | KeyCode::Char('k') => self.advance_focused_model(-1),
            KeyCode::Char('r') => {
                self.range = self.range.cycle();
                self.focused_model_index = 0;
                self.focused_provider_index = 0;
                self.search = None;
                self.recompute();
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.should_quit = true;
            }
            KeyCode::Char('s') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.copy_current_page();
            }
            KeyCode::Char('f') if matches!(self.page, Page::Models | Page::Providers) => {
                self.enter_search();
            }
            KeyCode::Char(value) => {
                if let Some(range) = TimeRange::from_shortcut(value) {
                    self.range = range;
                    self.focused_model_index = 0;
                    self.focused_provider_index = 0;
                    self.search = None;
                    self.recompute();
                }
            }
            _ => {}
        }
    }

    fn advance_focused_model(&mut self, delta: isize) {
        match self.page {
            Page::Models => {
                if self.snapshot.models.is_empty() {
                    return;
                }

                let current = self.focused_model_index as isize;
                let total = self.snapshot.models.len() as isize;
                let next = (current + delta).rem_euclid(total) as usize;
                self.focused_model_index = next;
            }
            Page::Providers => {
                if self.snapshot.providers.is_empty() {
                    return;
                }

                let current = self.focused_provider_index as isize;
                let total = self.snapshot.providers.len() as isize;
                let next = (current + delta).rem_euclid(total) as usize;
                self.focused_provider_index = next;
            }
            Page::Overview => {}
        }
    }

    fn enter_search(&mut self) {
        let (ids, focused) = match self.page {
            Page::Models => (
                self.snapshot
                    .models
                    .iter()
                    .map(|m| m.model_id.clone())
                    .collect::<Vec<_>>(),
                self.focused_model_index,
            ),
            Page::Providers => (
                self.snapshot
                    .providers
                    .iter()
                    .map(|p| p.provider_id.clone())
                    .collect::<Vec<_>>(),
                self.focused_provider_index,
            ),
            _ => return,
        };
        self.search = Some(SearchState::new(ids, focused));
    }

    fn update_search_filter(&mut self) {
        if let Some(search) = self.search.as_mut() {
            search.update_filter();
        }
    }

    fn set_status(&mut self, text: impl Into<String>) {
        self.status_message = Some(StatusMessage {
            text: text.into(),
            expires_at: Some(Instant::now() + STATUS_TTL),
        });
    }

    fn clear_expired_status(&mut self) {
        if self
            .status_message
            .as_ref()
            .and_then(|status| status.expires_at)
            .is_some_and(|expires_at| Instant::now() >= expires_at)
        {
            self.status_message = None;
        }
    }

    fn capture_current_page_buffer(&self) -> Result<ratatui::buffer::Buffer> {
        let backend = TestBackend::new(CONTENT_WIDTH, VIEWPORT_HEIGHT);
        let mut terminal = Terminal::new(backend)?;
        let frame = terminal.draw(|frame| self.render(frame))?;
        Ok(frame.buffer.clone())
    }

    fn copy_current_page(&mut self) {
        if self.copy_in_progress {
            self.set_status("Still rendering share card in background, please wait ...");
            return;
        }

        let job = match self.prepare_clipboard_job() {
            Ok(job) => job,
            Err(err) => {
                self.set_status(format!("Copy failed: {err}"));
                return;
            }
        };

        self.copy_in_progress = true;
        self.set_status("Rendering share card in background ...");

        let sender = self.clipboard_sender.clone();
        tokio::task::spawn_blocking(move || {
            let message = match copy_clipboard_job(job) {
                Ok(message) => message,
                Err(err) => format!("Copy failed: {err}"),
            };
            let _ = sender.send(ClipboardUpdate { message });
        });
    }

    fn prepare_clipboard_job(&self) -> Result<ClipboardJob> {
        Ok(ClipboardJob {
            buffer: self.capture_current_page_buffer()?,
            theme: self.theme.clone(),
            summary: self.current_page_summary(),
        })
    }

    fn current_page_summary(&self) -> String {
        match self.page {
            Page::Overview => format!(
                "oc-stats {}\nTokens: {}\nCost: {}\nSessions: {}\nMessages: {}\nPrompts: {}",
                self.range.label(),
                self.snapshot.overview.total_tokens,
                format_price_summary(&self.snapshot.overview.total_cost),
                self.snapshot.overview.sessions,
                self.snapshot.overview.messages,
                self.snapshot.overview.prompts,
            ),
            Page::Models => self
                .snapshot
                .models
                .iter()
                .take(8)
                .map(|row| {
                    format!(
                        "{}: {} tokens ({:.2}%)",
                        row.model_id, row.total_tokens, row.percentage
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Page::Providers => self
                .snapshot
                .providers
                .iter()
                .take(8)
                .map(|row| {
                    format!(
                        "{}: {} tokens ({:.2}%)",
                        row.provider_id, row.total_tokens, row.percentage
                    )
                })
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

fn clamp_index(index: usize, len: usize) -> usize {
    if len == 0 { 0 } else { index.min(len - 1) }
}

fn copy_clipboard_job(job: ClipboardJob) -> Result<String> {
    match copy_image_to_clipboard(job.buffer, job.theme) {
        Ok(()) => Ok("Successfully copied to your clipboard".to_string()),
        Err(_) => {
            copy_text_to_clipboard(&job.summary)?;
            Ok("Image export failed, copied text summary instead".to_string())
        }
    }
}

fn copy_text_to_clipboard(summary: &str) -> Result<()> {
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.set_text(summary.to_string())?;
    Ok(())
}

fn copy_image_to_clipboard(buffer: ratatui::buffer::Buffer, theme: Theme) -> Result<()> {
    let image = render_share_card(&buffer, &theme)?;
    let mut clipboard = arboard::Clipboard::new()?;
    clipboard.set_image(arboard::ImageData {
        width: image.width() as usize,
        height: image.height() as usize,
        bytes: Cow::Owned(image.into_raw()),
    })?;
    Ok(())
}

pub fn print_exit_art(theme_kind: ThemeKind) {
    type NumStr = [&'static str; 4];
    const O: NumStr = ["    ", "█▀▀█", "█  █", "▀▀▀▀"];
    const C: NumStr = ["    ", "█▀▀▀", "█   ", "▀▀▀▀"];
    const S: NumStr = ["    ", "▄▀▀▀", "▀▀▀█", "▀▀▀ "];
    const T: NumStr = [" ▄  ", "▀█▀▀", " █  ", "  ▀▀"];
    const A: NumStr = ["    ", "█▀▀█", "█  █", "▀▀▀ ▀"];

    fn eprint_last_line(str: &str, theme: ThemeKind) {
        for ch in str.chars() {
            match ch {
                ' ' => eprint!(
                    "{}",
                    match theme {
                        ThemeKind::Dark => "▀".bright_black(),
                        ThemeKind::Light => "▀".bright_white(),
                    }
                ),
                ch => eprint!("{}", ch),
            }
        }
    }

    fn line_2_oc(str: &str, theme: ThemeKind) -> ColoredString {
        match theme {
            ThemeKind::Dark => str.bright_black().on_black(),
            ThemeKind::Light => str.bright_black().on_bright_white(),
        }
    }

    fn line_2_stats(str: &str, theme: ThemeKind) -> ColoredString {
        match theme {
            ThemeKind::Dark => str.on_bright_black(),
            ThemeKind::Light => str.on_bright_white(),
        }
    }

    for (idx, (o, c, s, t, a)) in itertools::izip!(O, C, S, T, A).enumerate() {
        match idx {
            0..2 => eprintln!(
                "  {o} {c}  {s} {t} {a} {t} {s}",
                o = o.bright_black(),
                c = c.bright_black(),
            ),
            2 => eprintln!(
                "  {o} {c}  {s} {t} {a} {t} {s}",
                o = line_2_oc(o, theme_kind),
                c = line_2_oc(c, theme_kind),
                s = line_2_stats(s, theme_kind),
                t = line_2_stats(t, theme_kind),
                a = line_2_stats(a, theme_kind),
            ),
            3 => {
                eprint!("  {o} {c}  ", o = o.bright_black(), c = c.bright_black());
                eprint_last_line(s, theme_kind);
                eprint!(" ");
                eprint_last_line(t, theme_kind);
                eprint!(" ");
                eprint_last_line(a, theme_kind);
                eprint_last_line(t, theme_kind);
                eprint!(" ");
                eprint_last_line(s, theme_kind);
                eprintln!();
            }
            _ => unreachable!(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::App;
    use crate::cache::models_cache::{PricingAvailability, PricingCatalog};
    use crate::db::models::{
        AppData, DataSourceKind, ImportStats, InputOptions, TokenUsage, UsageEvent,
    };
    use crate::ui::theme::Theme;
    use crate::utils::pricing::ZeroCostBehavior;
    use chrono::{Datelike, Local, NaiveDate, TimeZone};
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    fn empty_pricing_catalog() -> PricingCatalog {
        PricingCatalog {
            models: BTreeMap::new(),
            cache_path: PathBuf::from("/tmp/models.json"),
            refresh_needed: false,
            availability: PricingAvailability::Empty,
            load_notice: None,
        }
    }

    fn usage_event_on(
        date: NaiveDate,
        session_id: &str,
        provider_id: &str,
        model_id: &str,
        input_tokens: u64,
    ) -> UsageEvent {
        let created_at = Local
            .with_ymd_and_hms(date.year(), date.month(), date.day(), 9, 30, 0)
            .single()
            .unwrap();

        UsageEvent {
            session_id: session_id.to_string(),
            parent_session_id: None,
            session_title: None,
            session_started_at: Some(created_at),
            session_archived_at: None,
            project_name: None,
            project_path: None,
            provider_id: Some(provider_id.to_string()),
            model_id: model_id.to_string(),
            agent: None,
            finish_reason: Some("stop".to_string()),
            tokens: TokenUsage {
                input: input_tokens,
                output: 0,
                cache_read: 0,
                cache_write: 0,
            },
            created_at: Some(created_at),
            completed_at: Some(created_at),
            stored_cost_usd: None,
            source: DataSourceKind::Json,
        }
    }

    fn app_data(events: Vec<UsageEvent>) -> AppData {
        AppData {
            events,
            messages: Vec::new(),
            session_records: Vec::new(),
            import_stats: ImportStats::default(),
            sessions: Vec::new(),
            source: DataSourceKind::Json,
        }
    }

    fn test_app(data: AppData) -> App {
        App::new(
            InputOptions {
                database_path: None,
                json_path: None,
            },
            data,
            empty_pricing_catalog(),
            Theme::builtin_dark(),
            ZeroCostBehavior::KeepZero,
        )
    }

    #[test]
    fn successful_refresh_replaces_data_and_clamps_focus() {
        let date = Local::now().date_naive();
        let mut app = test_app(app_data(vec![usage_event_on(
            date, "ses_old", "openai", "gpt-5", 10,
        )]));
        app.focused_model_index = 10;
        app.focused_provider_index = 10;
        app.refresh_in_progress = true;

        app.apply_data_refresh_result(
            Ok(app_data(vec![usage_event_on(
                date,
                "ses_new",
                "anthropic",
                "claude-sonnet",
                20,
            )])),
            Local
                .with_ymd_and_hms(date.year(), date.month(), date.day(), 10, 0, 0)
                .single()
                .unwrap(),
        );

        assert!(!app.refresh_in_progress);
        assert_eq!(app.snapshot.overview.total_tokens, 20);
        assert_eq!(app.focused_model_index, 0);
        assert_eq!(app.focused_provider_index, 0);
        assert_eq!(app.snapshot.models[0].model_id, "claude-sonnet");
        assert_eq!(app.snapshot.providers[0].provider_id, "anthropic");
    }

    #[test]
    fn failed_refresh_keeps_existing_data() {
        let date = Local::now().date_naive();
        let mut app = test_app(app_data(vec![usage_event_on(
            date, "ses_old", "openai", "gpt-5", 10,
        )]));
        app.refresh_in_progress = true;

        app.apply_data_refresh_result(
            Err("database locked".to_string()),
            Local
                .with_ymd_and_hms(date.year(), date.month(), date.day(), 10, 0, 0)
                .single()
                .unwrap(),
        );

        assert!(!app.refresh_in_progress);
        assert_eq!(app.snapshot.overview.total_tokens, 10);
        assert_eq!(app.data.events[0].session_id, "ses_old");
    }
}
