use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{List, ListItem, ListState, Paragraph},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use super::model::{
    HistoryView, MainUi, Notice, Page, Reader, ServiceAction, SortOrder, StateFilter, Tone,
    display_path, kind_name, state_name,
};
use crate::protocol::{HistoryRecord, ServiceInfo, ServiceKind, ServiceState};

pub(super) fn colors_enabled() -> bool {
    std::env::var_os("NO_COLOR").is_none_or(|value| value.is_empty())
}

fn tone_style(tone: Tone) -> Style {
    if !colors_enabled() {
        return Style::default();
    }
    Style::default().fg(match tone {
        Tone::Accent => Color::Cyan,
        Tone::Success => Color::Green,
        Tone::Warning => Color::Yellow,
        Tone::Error => Color::Red,
    })
}

fn muted() -> Style {
    Style::default().add_modifier(Modifier::DIM)
}
fn selected_style() -> Style {
    Style::default()
        .fg(Color::Reset)
        .bg(Color::Reset)
        .add_modifier(Modifier::REVERSED)
}

pub(super) fn danger_style(selected: bool) -> Style {
    if selected && colors_enabled() {
        Style::default()
            .fg(Color::Black)
            .bg(Color::Red)
            .remove_modifier(Modifier::REVERSED)
    } else if selected {
        selected_style()
    } else {
        tone_style(Tone::Error)
    }
}

pub(super) fn usable(area: Rect) -> bool {
    area.width >= 40 && area.height >= 10
}
/// Key/description pairs keep styling and cell-width measurement in one place.
pub(super) type Footer = &'static [(&'static str, &'static str)];
pub(super) const SERVICES: Footer = &[
    ("/", "find"),
    ("enter", "open"),
    ("?", "help"),
    ("q", "quit"),
];
pub(super) const SERVICES_SEARCH: Footer =
    &[("↑↓", "select"), ("enter", "apply"), ("esc", "cancel")];
pub(super) const SERVICES_FILTERED: Footer = &[("enter", "open"), ("?", "help"), ("esc", "clear")];
pub(super) const SERVICES_FILTERED_EMPTY: Footer =
    &[("/", "find"), ("?", "help"), ("esc", "clear")];
pub(super) const EMPTY: Footer = &[("?", "help"), ("esc/q", "quit")];
pub(super) const ACTIONS: Footer = &[("enter", "select"), ("?", "help"), ("esc/q", "back")];
pub(super) const CONFIRM: Footer = &[("enter", "select"), ("?", "help"), ("esc/q", "cancel")];
pub(super) const HISTORY: Footer = &[("enter", "open"), ("?", "help"), ("esc/q", "back")];
pub(super) const CONTENT: Footer = &[("↑↓", "scroll"), ("?", "help"), ("esc/q", "back")];
pub(super) const HELP: Footer = &[("↑↓", "scroll"), ("?/esc/q", "back")];
pub(super) const ERROR: Footer = &[("↑↓", "scroll"), ("esc/q", "back")];
pub(super) const CRASH: Footer = &[("enter/y", "open log"), ("n/esc", "cancel")];

fn inner_width(area: Rect) -> u16 {
    area.width
        .saturating_sub(if area.width < 80 { 2 } else { 4 })
}

fn footer_width(footer: Footer) -> usize {
    footer
        .iter()
        .map(|(key, description)| key.width() + 1 + description.width())
        .sum::<usize>()
        + footer.len().saturating_sub(1) * 3
}

fn shared_list(footer: Footer) -> bool {
    footer == SERVICES
        || footer == SERVICES_SEARCH
        || footer == SERVICES_FILTERED
        || footer == SERVICES_FILTERED_EMPTY
        || footer == ACTIONS
        || footer == EMPTY
}

fn footer_rows(width: u16, footer: Footer, items: Option<usize>) -> u16 {
    let footer = if items.is_some() && shared_list(footer) {
        SERVICES
    } else {
        footer
    };
    if usize::from(width) >= footer_width(footer) + 2 + 20 {
        1
    } else {
        2
    }
}

fn work_width(area: Rect, footer: Footer, items: Option<usize>) -> u16 {
    if items.is_some() {
        let max = if shared_list(footer) { 104 } else { 76 };
        inner_width(area).min(max)
    } else {
        inner_width(area)
    }
}

pub(super) fn body_rows(area: Rect, footer: Footer, items: Option<usize>) -> usize {
    let available = usize::from(
        area.height
            .saturating_sub(5 + footer_rows(work_width(area, footer, items), footer, items)),
    )
    .max(1);
    items.map_or(available, |count| {
        if shared_list(footer) {
            (count.max(ServiceAction::ALL.len()) + 1).min(available)
        } else {
            count.max(6).min(available)
        }
    })
}

fn list_gap(rows: usize, footer: Footer, items: Option<usize>) -> usize {
    usize::from(items.is_some() && shared_list(footer) && rows > ServiceAction::ALL.len())
}

/// Shared separator, final footer row, and trailing body gap for browsing/editing.
pub(super) fn management_geometry(area: Rect, count: usize) -> (u16, u16, u16) {
    let rows = body_rows(area, SERVICES, Some(count));
    let separator = area.y + 3 + rows as u16;
    (
        separator,
        separator
            + footer_rows(
                work_width(area, SERVICES, Some(count)),
                SERVICES,
                Some(count),
            ),
        list_gap(rows, SERVICES, Some(count)) as u16,
    )
}

pub(super) fn main_rows(area: Rect, ui: &MainUi) -> usize {
    let items = if ui.help.is_some() || ui.message.is_some() {
        None
    } else {
        Some(match ui.page {
            Page::Services => ui.services.len(),
            Page::Actions { .. } => ui.services.len().max(ServiceAction::ALL.len()),
            Page::ConfirmDisable { .. } => 6,
        })
    };
    let footer = main_footer(ui);
    let rows = body_rows(area, footer, items);
    rows - list_gap(rows, footer, items)
}

pub(super) fn main_footer(ui: &MainUi) -> Footer {
    if ui.help.is_some() {
        HELP
    } else if ui.message.is_some() {
        ERROR
    } else {
        match ui.page {
            Page::Services if ui.services.is_empty() => EMPTY,
            Page::Services if ui.search_editing => SERVICES_SEARCH,
            Page::Services if ui.has_active_filter() => {
                if ui.visible_indices().is_empty() {
                    SERVICES_FILTERED_EMPTY
                } else {
                    SERVICES_FILTERED
                }
            }
            Page::Services => SERVICES,
            Page::Actions { .. } => ACTIONS,
            Page::ConfirmDisable { .. } => CONFIRM,
        }
    }
}

struct PageAreas {
    header: Rect,
    body: Rect,
    detail: Rect,
}

/// All managed screens share this borderless frame. Attach owns the raw terminal.
fn page(
    frame: &mut Frame<'_>,
    title: &str,
    count: &str,
    footer: Footer,
    items: Option<usize>,
    tone: Tone,
) -> Option<PageAreas> {
    let area = frame.area();
    if !usable(area) {
        frame.render_widget(Paragraph::new("Resize to 40x10\nesc/q back/quit"), area);
        return None;
    }
    let margin = if area.width < 80 { 1 } else { 2 };
    let width = work_width(area, footer, items);
    let header = Rect::new(area.x + margin, area.y + 1, width, 1);
    let body = Rect::new(
        area.x + margin,
        area.y + 3,
        width,
        body_rows(area, footer, items) as u16,
    );
    let footer_area = Rect::new(
        body.x,
        body.bottom() + 1,
        width,
        footer_rows(width, footer, items),
    );
    if !title.is_empty() {
        let count = if count.is_empty() {
            String::new()
        } else {
            format!(" · {count}")
        };
        let title = clip(
            title,
            usize::from(width).saturating_sub(count.width()),
            false,
        );
        frame.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(title, tone_style(tone).add_modifier(Modifier::BOLD)),
                Span::styled(&count, muted()),
            ])),
            header,
        );
    }
    // The initial loading skeleton keeps this line so loaded content only fills in.
    if items.is_some() && shared_list(footer) {
        frame.render_widget(
            Paragraph::new("─".repeat(usize::from(width))).style(muted()),
            Rect::new(body.x, body.bottom(), width, 1),
        );
    }
    let width = footer_width(footer) as u16;
    let keys = Rect::new(body.right() - width, footer_area.bottom() - 1, width, 1);
    frame.render_widget(Paragraph::new(footer_line(footer)), keys);
    Some(PageAreas {
        header,
        body: Rect {
            height: body.height - list_gap(usize::from(body.height), footer, items) as u16,
            ..body
        },
        detail: Rect::new(
            body.x,
            footer_area.y,
            if footer_area.height == 1 {
                body.width - width - 2
            } else {
                body.width
            },
            1,
        ),
    })
}

/// Measure terminal cells and retain whole grapheme clusters, including combining marks.
pub(super) fn clip(text: &str, width: usize, tail: bool) -> String {
    let text: String = text.chars().filter(|c| !c.is_control()).collect();
    if text.width() <= width {
        return text;
    }
    if width == 0 {
        return String::new();
    }
    let graphemes: Vec<_> = text.graphemes(true).collect();
    let mut kept = Vec::new();
    let mut used = 1;
    let iter: Box<dyn Iterator<Item = &&str>> = if tail {
        Box::new(graphemes.iter().rev())
    } else {
        Box::new(graphemes.iter())
    };
    for part in iter {
        if used + part.width() > width {
            break;
        }
        used += part.width();
        kept.push(*part);
    }
    if tail {
        kept.reverse();
        format!("…{}", kept.concat())
    } else {
        format!("{}…", kept.concat())
    }
}

pub(super) fn wrapped(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut lines = Vec::new();
    for source in text.split('\n') {
        let mut line = String::new();
        let mut used = 0;
        for part in source.graphemes(true) {
            let part = if part == "\t" { "    " } else { part };
            if part.chars().any(char::is_control) {
                continue;
            }
            let cells = part.width();
            if used + cells > width && !line.is_empty() {
                lines.push(std::mem::take(&mut line));
                used = 0;
            }
            line.push_str(part);
            used += cells;
        }
        lines.push(line);
    }
    lines
}

fn list(frame: &mut Frame<'_>, area: Rect, items: Vec<ListItem<'_>>, selected: usize) -> ListState {
    list_with_highlight(frame, area, items, selected, selected_style())
}

fn list_with_highlight(
    frame: &mut Frame<'_>,
    area: Rect,
    items: Vec<ListItem<'_>>,
    selected: usize,
    highlight: Style,
) -> ListState {
    let mut state = ListState::default();
    if !items.is_empty() {
        state.select(Some(selected.min(items.len() - 1)));
    }
    // Reserve the same two-cell inset for every row, outside the highlight.
    let inset = area.width.min(2);
    frame.render_stateful_widget(
        List::new(items).highlight_style(highlight),
        Rect {
            x: area.x + inset,
            width: area.width - inset,
            ..area
        },
        &mut state,
    );
    state
}

fn text_page(
    frame: &mut Frame<'_>,
    title: &str,
    lines: Vec<Line<'static>>,
    scroll: &mut usize,
    footer: Footer,
    detail: &str,
    tone: Tone,
) {
    let Some(areas) = page(frame, title, "", footer, None, tone) else {
        return;
    };
    *scroll = (*scroll).min(lines.len().saturating_sub(usize::from(areas.body.height)));
    let total = lines.len();
    let visible: Vec<_> = lines
        .into_iter()
        .skip(*scroll)
        .take(usize::from(areas.body.height))
        .collect();
    frame.render_widget(Paragraph::new(visible), areas.body);
    frame.render_widget(
        Paragraph::new(if detail.is_empty() {
            if total > usize::from(areas.body.height) {
                format!("{}/{}", *scroll + 1, total)
            } else {
                String::new()
            }
        } else {
            clip(detail, usize::from(areas.detail.width), false)
        })
        .style(muted()),
        areas.detail,
    );
}

fn content_width(frame: &Frame<'_>) -> usize {
    usize::from(inner_width(frame.area()))
}

fn help_lines(content: &str, width: usize) -> Vec<Line<'static>> {
    let key_width = content
        .lines()
        .filter_map(|line| line.split_once("  "))
        .map(|(key, _)| key.width())
        .max()
        .unwrap_or(0);
    let indent = (key_width + 4).min(width.saturating_sub(1));
    let mut lines = Vec::new();
    for line in content.lines() {
        if let Some((key, description)) = line.split_once("  ") {
            for (index, part) in wrapped(description, width.saturating_sub(indent).max(1))
                .into_iter()
                .enumerate()
            {
                let prefix = if index == 0 {
                    format!(
                        "  {key}{}",
                        " ".repeat(indent.saturating_sub(key.width() + 2))
                    )
                } else {
                    " ".repeat(indent)
                };
                lines.push(Line::from(vec![
                    Span::styled(prefix, tone_style(Tone::Accent)),
                    Span::raw(part),
                ]));
            }
        } else {
            lines.extend(wrapped(line, width).into_iter().map(Line::from));
        }
    }
    lines
}

fn footer_line(footer: Footer) -> Line<'static> {
    key_hints(footer, "   ")
}

pub(super) fn key_hints(footer: Footer, gap: &'static str) -> Line<'static> {
    let mut spans = Vec::new();
    for (index, (key, description)) in footer.iter().enumerate() {
        if index > 0 {
            spans.push(Span::raw(gap));
        }
        spans.push(Span::styled(*key, tone_style(Tone::Accent)));
        spans.push(Span::styled(format!(" {description}"), muted()));
    }
    Line::from(spans)
}

pub(super) fn draw_help(
    frame: &mut Frame<'_>,
    title: &str,
    content: &str,
    scroll: &mut usize,
    footer: Footer,
) {
    let area = frame.area();
    if !usable(area) {
        frame.render_widget(Paragraph::new("Resize to 40x10\nesc back"), area);
        return;
    }
    let margin = if area.width < 80 { 1 } else { 2 };
    let width = inner_width(area);
    let x = area.x + margin;
    let lines = help_lines(content, usize::from(width));
    let total = lines.len();
    let capacity = usize::from(area.height - 6);
    *scroll = (*scroll).min(total.saturating_sub(capacity));
    let visible: Vec<_> = lines.into_iter().skip(*scroll).take(capacity).collect();
    let height = visible.len() as u16;
    frame.render_widget(
        Paragraph::new(clip(title, usize::from(width), false))
            .style(tone_style(Tone::Accent).add_modifier(Modifier::BOLD)),
        Rect::new(x, area.y + 1, width, 1),
    );
    frame.render_widget(
        Paragraph::new(visible),
        Rect::new(x, area.y + 3, width, height),
    );
    // Help key rows start two cells inside the reading area.
    let footer_y = area.y + 4 + height;
    let key_width = footer_width(footer) as u16;
    frame.render_widget(
        Paragraph::new(footer_line(footer)),
        Rect::new(x + 2, footer_y, key_width, 1),
    );
    if total > capacity {
        let available = width.saturating_sub(2 + key_width + 2);
        let position = clip(
            &format!("{}/{}", *scroll + 1, total),
            usize::from(available),
            true,
        );
        let position_width = position.width() as u16;
        frame.render_widget(
            Paragraph::new(position).style(muted()),
            Rect::new(x + width - position_width, footer_y, position_width, 1),
        );
    }
}

pub(super) fn draw_reader(frame: &mut Frame<'_>, reader: &mut Reader, footer: Footer) {
    if footer == HELP {
        draw_help(
            frame,
            &reader.title,
            &reader.content,
            &mut reader.scroll,
            footer,
        );
        return;
    }
    let lines = wrapped(&reader.content, content_width(frame))
        .into_iter()
        .map(Line::from)
        .collect();
    text_page(
        frame,
        &reader.title,
        lines,
        &mut reader.scroll,
        footer,
        "",
        reader.tone,
    );
}

pub(super) fn draw_main(frame: &mut Frame<'_>, ui: &mut MainUi, progress: &str) {
    if let Some(help) = &mut ui.help {
        draw_reader(frame, help, HELP);
        return;
    }
    if let Some(message) = &mut ui.message {
        draw_reader(frame, message, ERROR);
        return;
    }
    let viewport = (frame.area().width, frame.area().height);
    let visible_rows = main_rows(frame.area(), ui);
    if ui.viewport != viewport {
        match &mut ui.page {
            Page::Services => {
                let len = ui.visible_indices().len();
                ui.clamp_list_scroll(len, visible_rows);
            }
            Page::Actions { selected, scroll } => {
                *scroll = selected.saturating_sub(visible_rows.saturating_sub(1));
            }
            Page::ConfirmDisable { .. } => {}
        }
        ui.viewport = viewport;
    }
    let progress_notice = (!progress.is_empty()).then(|| Notice::new(progress, Tone::Warning));
    let notice = progress_notice
        .as_ref()
        .or_else(|| ui.notice(std::time::Instant::now()))
        .cloned();
    if matches!(ui.page, Page::Services) {
        draw_services(frame, ui, notice.as_ref());
        return;
    }
    let service = ui.selected_service().cloned();
    match &mut ui.page {
        Page::Services => unreachable!(),
        Page::Actions { selected, scroll } => {
            let Some(service) = service.as_ref() else {
                return;
            };
            let Some(areas) = page(
                frame,
                &format!("{} / actions", service.name),
                "",
                ACTIONS,
                Some(ui.services.len().max(ServiceAction::ALL.len())),
                Tone::Accent,
            ) else {
                return;
            };
            frame.render_widget(
                Paragraph::new(clip(
                    &display_path(&service.directory),
                    usize::from(areas.body.width),
                    true,
                ))
                .style(muted()),
                Rect::new(areas.body.x, areas.body.y - 1, areas.body.width, 1),
            );
            let rows = usize::from(areas.body.height);
            *scroll = (*scroll)
                .min(*selected)
                .max(selected.saturating_sub(rows.saturating_sub(1)))
                .min(ServiceAction::ALL.len().saturating_sub(rows));
            let lines: Vec<Line> = ServiceAction::ALL
                .iter()
                .enumerate()
                .skip(*scroll)
                .take(rows)
                .map(|(i, action)| {
                    Line::from(vec![
                        Span::styled(
                            "  ",
                            Style::default()
                                .fg(Color::Reset)
                                .bg(Color::Reset)
                                .remove_modifier(Modifier::REVERSED),
                        ),
                        Span::styled(
                            format!("{:<10} ", action.label()),
                            if *action == ServiceAction::Edit && service.config_file.is_none() {
                                muted()
                            } else if i != *selected && *action == ServiceAction::Disable {
                                tone_style(Tone::Error)
                            } else {
                                Style::default()
                            },
                        ),
                        Span::styled(
                            action.key().to_string(),
                            if *action == ServiceAction::Edit && service.config_file.is_none() {
                                muted()
                            } else if i == *selected {
                                Style::default()
                            } else {
                                tone_style(Tone::Accent)
                            },
                        ),
                    ])
                    .style(if i == *selected {
                        if *action == ServiceAction::Disable {
                            danger_style(true)
                        } else {
                            selected_style()
                        }
                    } else {
                        Style::default()
                    })
                })
                .collect();
            frame.render_widget(Paragraph::new(lines), areas.body);
            draw_service_detail(
                frame,
                areas.detail,
                Some(service),
                ui.unavailable.is_some(),
                notice.as_ref(),
            );
        }

        Page::ConfirmDisable { confirm, .. } => {
            let Some(service) = service.as_ref() else {
                return;
            };
            let Some(areas) = page(
                frame,
                &format!("{} / disable", service.name),
                "",
                CONFIRM,
                Some(6),
                Tone::Accent,
            ) else {
                return;
            };
            frame.render_widget(
                Paragraph::new("Stops and unregisters service.").style(tone_style(Tone::Error)),
                Rect {
                    height: 1,
                    ..areas.body
                },
            );
            let items = vec![
                ListItem::new("Cancel"),
                ListItem::new("Disable").style(danger_style(false)),
            ];
            list_with_highlight(
                frame,
                Rect {
                    y: areas.body.y + 1,
                    height: areas.body.height - 1,
                    width: 9,
                    ..areas.body
                },
                items,
                usize::from(*confirm),
                if *confirm {
                    danger_style(true)
                } else {
                    selected_style()
                },
            );
            draw_service_detail(
                frame,
                areas.detail,
                Some(service),
                ui.unavailable.is_some(),
                notice.as_ref(),
            );
        }
    }
}

fn draw_services_header(
    frame: &mut Frame<'_>,
    area: Rect,
    ui: &MainUi,
    visible_len: usize,
    overflow: bool,
) {
    let total = ui.services.len();
    let stale = ui.unavailable.is_some();
    let position = if !ui.initial_loading && overflow && visible_len > 0 {
        format!("{}/{visible_len}", ui.selected + 1)
    } else {
        String::new()
    };
    let width = usize::from(area.width);
    let pos_width = position.width();
    let show_pos = !position.is_empty() && width >= 6 + 2 + pos_width;
    let left_limit = if show_pos {
        width - pos_width - 2
    } else {
        width
    };
    let mut spans = vec![Span::styled(
        "served",
        tone_style(Tone::Accent).add_modifier(Modifier::BOLD),
    )];
    let mut used = "served".width();
    if !ui.initial_loading {
        let count_text = if stale {
            " · stale".to_owned()
        } else if ui.has_active_filter() {
            format!(
                " · {visible_len}/{total} {}",
                if total == 1 { "service" } else { "services" }
            )
        } else {
            format!(
                " · {total} {}",
                if total == 1 { "service" } else { "services" }
            )
        };
        let clipped_count = clip(&count_text, left_limit.saturating_sub(used), false);
        used += clipped_count.width();
        spans.push(Span::styled(clipped_count, muted()));
        if !stale && total > 0 {
            let mut failed = 0_usize;
            let mut restarting = 0_usize;
            let mut starting = 0_usize;
            let mut running = 0_usize;
            let mut stopped = 0_usize;
            for service in &ui.services {
                match service.state {
                    ServiceState::Failed => failed += 1,
                    ServiceState::Restarting => restarting += 1,
                    ServiceState::Starting => starting += 1,
                    ServiceState::Running => running += 1,
                    ServiceState::Stopped => stopped += 1,
                }
            }
            let segments = [
                (failed, "failed", tone_style(Tone::Error)),
                (restarting, "restarting", tone_style(Tone::Warning)),
                (starting, "starting", tone_style(Tone::Warning)),
                (running, "running", tone_style(Tone::Success)),
                (stopped, "stopped", muted()),
            ];
            for (count, label, style) in segments {
                if count == 0 {
                    continue;
                }
                let text = format!("{count} {label}");
                let needed = 3 + text.width();
                if used + needed <= left_limit {
                    spans.push(Span::styled(" · ", muted()));
                    spans.push(Span::styled(text, style));
                    used += needed;
                }
            }
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
    if show_pos {
        frame.render_widget(
            Paragraph::new(position).style(muted()),
            Rect::new(area.right() - pos_width as u16, area.y, pos_width as u16, 1),
        );
    }
}

fn filter_style(filter: StateFilter) -> Style {
    match filter {
        StateFilter::Running => tone_style(Tone::Success),
        StateFilter::Issues => tone_style(Tone::Warning),
        StateFilter::Stopped | StateFilter::All => Style::default(),
    }
}

fn draw_view_bar(frame: &mut Frame<'_>, area: Rect, ui: &MainUi) {
    let width = usize::from(area.width);
    if width == 0 {
        return;
    }
    if ui.search_editing {
        let mut right_parts = Vec::new();
        if ui.state_filter != StateFilter::All {
            right_parts.push(format!("filter: {}", ui.state_filter.label()));
        }
        if ui.sort_order != SortOrder::Name {
            right_parts.push(format!("sort: {}", ui.sort_order.label()));
        }
        let right = right_parts.join(" · ");
        let show_right = !right.is_empty() && width >= right.width() + 14;
        let left_width = if show_right {
            width - right.width() - 2
        } else {
            width
        };
        let query_width = left_width.saturating_sub(2).max(1);
        let cursor = ui.search_cursor.min(ui.search.len());
        let before = &ui.search[..cursor];
        let after = &ui.search[cursor..];
        let (cursor_glyph, rest) = if let Some(first) = after.graphemes(true).next() {
            (first, &after[first.len()..])
        } else {
            (" ", "")
        };
        let cursor_w = cursor_glyph.width().max(1);
        let before_display = if before.width() + cursor_w + rest.width() <= query_width {
            before.to_owned()
        } else {
            clip(before, query_width.saturating_sub(cursor_w), true)
        };
        let rest_budget = query_width.saturating_sub(before_display.width() + cursor_w);
        let rest_display = if rest.width() <= rest_budget {
            rest.to_owned()
        } else if rest_budget > 0 {
            clip(rest, rest_budget, false)
        } else {
            String::new()
        };
        let mut spans = vec![
            Span::styled("/ ", tone_style(Tone::Accent)),
            Span::raw(before_display),
            Span::styled(cursor_glyph.to_owned(), selected_style()),
        ];
        if !rest_display.is_empty() {
            spans.push(Span::raw(rest_display));
        }
        frame.render_widget(
            Paragraph::new(Line::from(spans)),
            Rect::new(area.x, area.y, left_width as u16, 1),
        );
        if show_right {
            let right_w = right.width() as u16;
            frame.render_widget(
                Paragraph::new(right).style(muted()),
                Rect::new(area.right() - right_w, area.y, right_w, 1),
            );
        }
        return;
    }

    let mut spans = Vec::new();
    let mut used = 0_usize;
    let query = ui.search.trim();
    let mut suffix_width = 0_usize;
    if ui.state_filter != StateFilter::All {
        suffix_width += "filter: ".width() + ui.state_filter.label().width();
    }
    if ui.sort_order != SortOrder::Name {
        if suffix_width > 0 {
            suffix_width += 3;
        }
        suffix_width += "sort: ".width() + ui.sort_order.label().width();
    }
    if !query.is_empty() {
        let reserve = if suffix_width > 0 {
            (suffix_width + 3).min(width.saturating_sub(6))
        } else {
            0
        };
        let budget = width.saturating_sub(2 + reserve);
        let clipped = clip(query, budget, false);
        spans.push(Span::styled("/ ", tone_style(Tone::Accent)));
        used += 2 + clipped.width();
        spans.push(Span::raw(clipped));
    }
    if ui.state_filter != StateFilter::All {
        let sep = if used > 0 { 3 } else { 0 };
        let needed = sep + "filter: ".width() + ui.state_filter.label().width();
        if used + needed <= width {
            if sep > 0 {
                spans.push(Span::styled(" · ", muted()));
            }
            spans.push(Span::styled("filter: ", muted()));
            spans.push(Span::styled(
                ui.state_filter.label(),
                filter_style(ui.state_filter),
            ));
            used += needed;
        }
    }
    if ui.sort_order != SortOrder::Name {
        let sep = if used > 0 { 3 } else { 0 };
        let needed = sep + "sort: ".width() + ui.sort_order.label().width();
        if used + needed <= width {
            if sep > 0 {
                spans.push(Span::styled(" · ", muted()));
            }
            spans.push(Span::styled("sort: ", muted()));
            spans.push(Span::styled(
                ui.sort_order.label(),
                tone_style(Tone::Accent),
            ));
        }
    }
    frame.render_widget(Paragraph::new(Line::from(spans)), area);
}

fn draw_services(frame: &mut Frame<'_>, ui: &mut MainUi, notice: Option<&Notice>) {
    let stale = ui.unavailable.is_some();
    let visible = ui.visible_indices();
    let footer = main_footer(ui);
    let Some(areas) = page(frame, "", "", footer, Some(ui.services.len()), Tone::Accent) else {
        return;
    };
    let body_height = usize::from(areas.body.height);
    ui.clamp_list_scroll(visible.len(), body_height);
    let overflow = !ui.initial_loading && visible.len() > body_height;
    draw_services_header(frame, areas.header, ui, visible.len(), overflow);
    if ui.initial_loading {
        return;
    }
    if ui.has_view_bar() {
        draw_view_bar(
            frame,
            Rect::new(areas.body.x, areas.body.y - 1, areas.body.width, 1),
            ui,
        );
    }
    if ui.services.is_empty() {
        let message = if stale {
            "Manager unavailable. Retrying…"
        } else {
            "No services. Use served enable,\nor served run -- <command>."
        };
        frame.render_widget(
            Paragraph::new(message).style(if stale {
                tone_style(Tone::Warning)
            } else {
                muted()
            }),
            areas.body,
        );
    } else if visible.is_empty() {
        let message = wrapped(
            "No matching services. Press esc to clear filter.",
            usize::from(areas.body.width),
        )
        .into_iter()
        .map(Line::from)
        .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(message).style(muted()), areas.body);
    } else {
        let scrollbar_cols = if overflow { 2 } else { 0 };
        let max_name = if areas.body.width >= 80 { 32 } else { 24 };
        let name_width = ui
            .services
            .iter()
            .map(|service| service.name.width())
            .max()
            .unwrap_or(0)
            .clamp(10, max_name)
            .min(
                usize::from(areas.body.width)
                    .saturating_sub(13 + scrollbar_cols)
                    .max(1),
            );
        let path_width =
            usize::from(areas.body.width).saturating_sub(name_width + 15 + scrollbar_cols);
        let show_path = path_width >= 14;
        let plain_inset = Style::default()
            .fg(Color::Reset)
            .bg(Color::Reset)
            .remove_modifier(Modifier::REVERSED);
        let lines: Vec<Line<'static>> = visible
            .iter()
            .enumerate()
            .skip(ui.list_scroll)
            .take(body_height)
            .map(|(row_index, &service_index)| {
                let service = &ui.services[service_index];
                let name = clip(&service.name, name_width, false);
                let spacing = " ".repeat(name_width.saturating_sub(name.width()) + 1);
                let state = state_name(&service.state);
                let mut spans = vec![Span::styled("  ", plain_inset)];
                if row_index == ui.selected {
                    spans.push(Span::styled(
                        format!("{name}{spacing}{state}"),
                        selected_style(),
                    ));
                } else {
                    spans.push(Span::raw(format!("{name}{spacing}")));
                    spans.push(Span::styled(state, state_style(&service.state)));
                }
                if show_path {
                    let state_pad = " ".repeat(10usize.saturating_sub(state.width()) + 2);
                    let path = display_path(&service.directory);
                    let inline_path = if service.kind == ServiceKind::Run {
                        let suffix = " · run";
                        let clipped = clip(&path, path_width.saturating_sub(suffix.width()), true);
                        format!("{clipped}{suffix}")
                    } else {
                        clip(&path, path_width, true)
                    };
                    spans.push(Span::raw(state_pad));
                    spans.push(Span::styled(inline_path, muted()));
                }
                Line::from(spans)
            })
            .collect();
        frame.render_widget(
            Paragraph::new(lines),
            Rect {
                width: areas.body.width.saturating_sub(scrollbar_cols as u16),
                ..areas.body
            },
        );
        if overflow {
            let thumb = (body_height * body_height / visible.len()).max(1);
            let max_scroll = visible.len() - body_height;
            let max_offset = body_height - thumb;
            let offset = if max_scroll == 0 {
                0
            } else {
                ui.list_scroll * max_offset / max_scroll
            };
            for row in 0..body_height {
                let active = (offset..offset + thumb).contains(&row);
                frame.render_widget(
                    Paragraph::new(if active { "┃" } else { "│" }).style(if active {
                        tone_style(Tone::Accent)
                    } else {
                        muted()
                    }),
                    Rect::new(areas.body.right() - 1, areas.body.y + row as u16, 1, 1),
                );
            }
        }
    }
    let selected_service = visible
        .get(ui.selected)
        .and_then(|&index| ui.services.get(index));
    draw_service_detail(frame, areas.detail, selected_service, stale, notice);
}

fn draw_service_detail(
    frame: &mut Frame<'_>,
    area: Rect,
    service: Option<&ServiceInfo>,
    stale: bool,
    notice: Option<&Notice>,
) {
    let detail = if stale {
        clip(
            "Manager unavailable; stale data. ? help",
            usize::from(area.width),
            false,
        )
    } else if let Some(notice) = notice {
        clip(&notice.text, usize::from(area.width), false)
    } else if let Some(service) = service {
        let kind = kind_name(&service.kind);
        let path = display_path(&service.directory);
        format!(
            "{} · {kind}",
            clip(
                &path,
                usize::from(area.width).saturating_sub(kind.len() + 3),
                true
            )
        )
    } else {
        String::new()
    };
    let style = if stale {
        tone_style(Tone::Warning)
    } else if let Some(notice) = notice {
        tone_style(notice.tone)
    } else {
        muted()
    };
    frame.render_widget(Paragraph::new(detail).style(style), area);
}

fn state_style(state: &ServiceState) -> Style {
    match state {
        ServiceState::Running => tone_style(Tone::Success),
        ServiceState::Starting | ServiceState::Restarting => tone_style(Tone::Warning),
        ServiceState::Failed => tone_style(Tone::Error),
        ServiceState::Stopped => Style::default(),
    }
}

pub(super) fn history_position(scroll: u64, total_lines: u64) -> (u64, u64) {
    if total_lines == 0 {
        (0, 0)
    } else {
        (scroll.min(total_lines.saturating_sub(1)) + 1, total_lines)
    }
}

pub(super) fn draw_history_list(
    frame: &mut Frame<'_>,
    name: &str,
    records: &[HistoryRecord],
    selected: usize,
) {
    let Some(areas) = page(
        frame,
        &format!("{name} / history"),
        &format!("{} runs", records.len()),
        HISTORY,
        Some(records.len()),
        Tone::Accent,
    ) else {
        return;
    };
    if records.is_empty() {
        frame.render_widget(
            Paragraph::new("No history available.").style(muted()),
            areas.body,
        );
    }
    let suffix_width = records
        .iter()
        .map(|record| {
            format!(
                "{} B {}",
                record.bytes,
                if record.persisted { "disk" } else { "memory" }
            )
            .width()
        })
        .max()
        .unwrap_or(0);
    let id_width = records
        .iter()
        .map(|record| record.id.width())
        .max()
        .unwrap_or(0)
        .clamp(10, 24)
        .min(usize::from(areas.body.width).saturating_sub(suffix_width + 3));
    let items = records
        .iter()
        .map(|record| {
            let suffix = format!(
                "{} B {}",
                record.bytes,
                if record.persisted { "disk" } else { "memory" }
            );
            let width = id_width;
            let id = clip(&record.id, width, false);
            ListItem::new(format!(
                "{id}{} {suffix}",
                " ".repeat(width.saturating_sub(id.width()))
            ))
        })
        .collect();
    list(
        frame,
        Rect {
            width: (id_width + suffix_width + 3).min(usize::from(areas.body.width)) as u16,
            ..areas.body
        },
        items,
        selected,
    );
    if let Some(record) = records.get(selected) {
        frame.render_widget(
            Paragraph::new(clip(&record.id, usize::from(areas.detail.width), false)).style(muted()),
            areas.detail,
        );
    }
}

pub(super) fn draw_history_content(frame: &mut Frame<'_>, name: &str, history: &HistoryView) {
    let Some(areas) = page(
        frame,
        &format!("{name} / {}", history.id),
        "",
        CONTENT,
        None,
        Tone::Accent,
    ) else {
        return;
    };
    // Preserve logical-line scrolling and avoid Paragraph's u16 scroll truncation.
    let lines: Vec<Line> = history
        .content
        .lines()
        .skip(usize::try_from(history.scroll).unwrap_or(usize::MAX))
        .flat_map(|line| wrapped(line, usize::from(areas.body.width)))
        .take(usize::from(areas.body.height))
        .map(Line::from)
        .collect();
    frame.render_widget(Paragraph::new(lines), areas.body);
    let (position, total) = history_position(history.scroll, history.total_lines);
    let fits = history.scroll == 0
        && total <= u64::from(areas.body.height)
        && history
            .content
            .lines()
            .flat_map(|line| wrapped(line, usize::from(areas.body.width)))
            .take(usize::from(areas.body.height) + 1)
            .count()
            <= usize::from(areas.body.height);
    frame.render_widget(
        Paragraph::new(if fits {
            String::new()
        } else {
            format!("{position}/{total}")
        })
        .style(muted()),
        areas.detail,
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};

    fn rendered(terminal: &Terminal<TestBackend>) -> String {
        terminal
            .backend()
            .buffer()
            .content
            .iter()
            .map(|cell| cell.symbol())
            .collect()
    }

    #[test]
    fn footers_align_and_match_paging_height_at_every_transition() {
        for footer in [
            SERVICES,
            SERVICES_SEARCH,
            SERVICES_FILTERED,
            SERVICES_FILTERED_EMPTY,
            EMPTY,
            ACTIONS,
            CONFIRM,
            HISTORY,
            CONTENT,
            HELP,
            ERROR,
            CRASH,
        ] {
            let threshold = footer_width(footer) as u16 + 24;
            for width in [40, (threshold - 1).max(40), threshold.max(40), 80, 120] {
                let mut terminal = Terminal::new(TestBackend::new(width, 10)).unwrap();
                terminal
                    .draw(|frame| {
                        let area = frame.area();
                        let areas = page(frame, "Title", "", footer, None, Tone::Accent).unwrap();
                        assert_eq!(
                            usize::from(areas.body.height),
                            body_rows(area, footer, None)
                        );
                        assert_eq!(areas.detail.y, if width < threshold { 7 } else { 8 });
                        assert!(areas.detail.width >= 20);
                        frame.render_widget(Paragraph::new("detail").style(muted()), areas.detail);
                    })
                    .unwrap();
                let buffer = terminal.backend().buffer();
                let margin = if width < 80 { 1 } else { 2 };
                let start = width - margin - footer_width(footer) as u16;
                let expected = footer
                    .iter()
                    .map(|(k, d)| format!("{k} {d}"))
                    .collect::<Vec<_>>()
                    .join("   ");
                let actual: String = (start..width - margin)
                    .map(|x| buffer[(x, 8)].symbol())
                    .collect();
                assert_eq!(actual, expected);
                assert!(!buffer[(start, 8)].modifier.contains(Modifier::DIM));
                let description = start + footer[0].0.width() as u16 + 1;
                assert!(buffer[(description, 8)].modifier.contains(Modifier::DIM));
            }
        }
    }

    #[test]
    fn help_footer_follows_content_and_aligns_with_keys() {
        for (width, height) in [(40, 10), (80, 24), (120, 40)] {
            for count in [3, 100] {
                for footer in [HELP, &[("esc", "back")][..]] {
                    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                    let content = (0..count)
                        .map(|i| format!("key  Row {i}"))
                        .collect::<Vec<_>>()
                        .join("\n");
                    let mut scroll = usize::MAX;
                    terminal
                        .draw(|frame| draw_help(frame, "Help", &content, &mut scroll, footer))
                        .unwrap();
                    let visible = count.min(usize::from(height - 6));
                    let y = 4 + visible as u16;
                    let x = if width < 80 { 3 } else { 4 };
                    let expected = footer
                        .iter()
                        .map(|(k, d)| format!("{k} {d}"))
                        .collect::<Vec<_>>()
                        .join("   ");
                    let buf = terminal.backend().buffer();
                    let actual: String = (x..x + expected.width() as u16)
                        .map(|col| buf[(col, y)].symbol())
                        .collect();
                    assert_eq!(actual, expected);
                    assert_eq!(buf[(x, 3)].symbol(), "k");
                    assert!((0..width).all(|col| buf[(col, y - 1)].symbol() == " "));
                    assert!(
                        (y + 1..height)
                            .all(|row| (0..width).all(|col| buf[(col, row)].symbol() == " "))
                    );
                    assert_eq!(scroll, count - visible);
                    if count > visible {
                        let position = format!("{}/{count}", scroll + 1);
                        let margin = if width < 80 { 1 } else { 2 };
                        let start = width - margin - position.width() as u16;
                        assert!(start >= x + expected.width() as u16 + 2);
                        let actual: String = (start..width - margin)
                            .map(|col| buf[(col, y)].symbol())
                            .collect();
                        assert_eq!(actual, position);
                    }
                }
            }
        }
    }

    #[test]
    fn feedback_keeps_footer_and_body_in_place() {
        let mut terminal = Terminal::new(TestBackend::new(80, 10)).unwrap();
        let mut reader = Reader::new("Reader", "row\n".repeat(40));
        for detail in [
            "",
            "starting api...",
            "Manager unavailable; actions disabled",
        ] {
            terminal
                .draw(|frame| {
                    text_page(
                        frame,
                        "Reader",
                        vec![Line::from("row"); 40],
                        &mut reader.scroll,
                        ACTIONS,
                        detail,
                        Tone::Accent,
                    );
                })
                .unwrap();
            let buffer = terminal.backend().buffer();
            assert_eq!(buffer[(2, 6)].symbol(), "r");
            assert_eq!(buffer[(2, 7)].symbol(), " ");
            assert_eq!(buffer[(78 - footer_width(ACTIONS) as u16, 8)].symbol(), "e");
        }
    }

    #[test]
    fn truncation_preserves_graphemes_and_path_suffixes() {
        assert_eq!(clip("服务名称", 5, false), "服务…");
        assert_eq!(clip("/very/long/项目", 7, true), "…g/项目");
        assert_eq!(clip("e\u{301}long", 2, false), "e\u{301}…");
        assert_eq!(clip("anything", 0, false), "");
        assert_eq!(wrapped("中文abcd", 4), vec!["中文", "abcd"]);
    }

    #[test]
    fn long_messages_are_fully_reachable_and_resize_clamps_scroll() {
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        let mut reader = Reader::new("Error", format!("{}\nEND", "诊断消息".repeat(200)));
        reader.key(crossterm::event::KeyCode::End, 2);
        terminal
            .draw(|frame| draw_reader(frame, &mut reader, &[("esc/q", "back")]))
            .unwrap();
        assert!(rendered(&terminal).contains("END"));
        let old = reader.scroll;
        terminal.backend_mut().resize(120, 40);
        terminal
            .draw(|frame| draw_reader(frame, &mut reader, &[("esc/q", "back")]))
            .unwrap();
        assert!(reader.scroll < old);
        assert!(rendered(&terminal).contains("END"));
    }

    #[test]
    fn help_keys_are_colored_and_wrapped_without_losing_text() {
        for width in [38, 76, 116] {
            let lines = help_lines(
                "ctrl+c  Quit; wait for pending action\n\nconnection refused",
                width,
            );
            let text: String = lines
                .iter()
                .flat_map(|line| line.spans.iter())
                .map(|span| span.content.as_ref())
                .collect();
            assert!(text.contains("ctrl+c"));
            assert!(text.contains("connection refused"));
            assert!(lines.iter().all(|line| line.width() <= width));
            assert_eq!(
                lines[0].spans[0].style.fg,
                if colors_enabled() {
                    Some(Color::Cyan)
                } else {
                    None
                }
            );
            assert_eq!(lines[0].spans[1].style.fg, None);
        }
    }

    #[test]
    fn empty_and_tiny_screens_have_recovery_instructions() {
        let mut terminal = Terminal::new(TestBackend::new(40, 10)).unwrap();
        let mut ui = MainUi::default();
        for width in [40, 80, 120] {
            terminal.backend_mut().resize(width, 10);
            terminal
                .draw(|frame| draw_main(frame, &mut ui, ""))
                .unwrap();
            assert!(rendered(&terminal).contains("served enable"));
            assert!(rendered(&terminal).contains("served run"));
            assert!(rendered(&terminal).contains("? help   esc/q quit"));
        }
        terminal.backend_mut().resize(30, 8);
        terminal
            .draw(|frame| draw_main(frame, &mut ui, ""))
            .unwrap();
        assert!(rendered(&terminal).contains("Resize to 40x10"));
        assert!(rendered(&terminal).contains("esc/q back/quit"));
        for key in [
            crossterm::event::KeyCode::Esc,
            crossterm::event::KeyCode::Char('q'),
        ] {
            assert_eq!(ui.key(key, false, 1), super::super::model::Intent::Quit);
        }
    }
}
