//! Presentation only: input, refresh and networking are owned by the caller.
use super::{
    catalog::{CatalogModel, SortKey},
    catalog_ui,
};
use chrono::{Local, Months, TimeZone, Utc};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Cell, Clear, Gauge, Paragraph, Row, Sparkline, Table, Tabs, Wrap},
};
use serde_json::Value;

pub struct View<'a> {
    pub endpoint: &'a str,
    pub period: &'a str,
    pub tab: usize,
    pub summary: Option<&'a Value>,
    pub daily: Option<&'a Value>,
    pub events: Option<&'a Value>,
    pub sessions: Option<&'a Value>,
    pub rates: Option<&'a Value>,
    pub session_rates: Option<&'a Value>,
    pub quota: Option<&'a Value>,
    pub status: &'a str,
    pub page: usize,
    pub model_offset: usize,
    pub catalog: Option<&'a [CatalogModel]>,
    pub show_model_detail: bool,
    pub model_detail_scroll: u16,
    pub catalog_selected: usize,
    pub catalog_sort_label: &'a str,
    pub catalog_sort_key: SortKey,
    pub catalog_filter: &'a str,
    pub catalog_filter_prompt: &'a str,
    pub catalog_detail_scroll: u16,
    pub catalog_status: &'a str,
    pub event_offset: usize,
    pub session_page: usize,
    pub session_offset: usize,
    pub show_event_detail: bool,
    pub show_event_error: bool,
    pub detail_scroll: usize,
    pub confirm_billing: bool,
    pub exact_counts: bool,
    pub paused: bool,
    pub last_updated: &'a str,
    pub error: Option<&'a str>,
}

const ACCENT: Color = Color::Cyan;
const MUTED: Color = Color::DarkGray;
const QUOTA_DEPLETION: Color = Color::Rgb(120, 45, 45);

// Models, endpoints and failures come from outside the terminal. Never pass
// embedded control sequences or unbounded server strings to a terminal.
fn clean(value: &str) -> String {
    value
        .chars()
        .take(120)
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn endpoint_label(value: &str) -> String {
    // Display only the origin: URL paths, userinfo, queries and fragments can
    // carry secrets and have no value in the status bar.
    match reqwest::Url::parse(value) {
        Ok(url) => {
            let host = url.host_str().unwrap_or("?");
            let host = if host.contains(':') && !host.starts_with('[') {
                format!("[{host}]")
            } else {
                host.to_owned()
            };
            clean(&format!(
                "{}://{}{}",
                url.scheme(),
                host,
                url.port().map(|p| format!(":{p}")).unwrap_or_default()
            ))
        }
        Err(_) => "invalid endpoint".into(),
    }
}

fn text(value: &Value, name: &str) -> String {
    value
        .get(name)
        .and_then(Value::as_str)
        .map(clean)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "—".into())
}

fn grouped_unsigned(value: u128) -> String {
    let s = value.to_string();
    let mut out = String::new();
    let chars: Vec<char> = s.chars().collect();
    for (i, c) in chars.iter().enumerate() {
        if i > 0 && (chars.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(*c);
    }
    out
}

fn count(value: Option<&Value>, exact: bool) -> String {
    let Some(value) = value else {
        return "—".into();
    };
    let signed = if let Some(n) = value.as_i64() {
        i128::from(n)
    } else if let Some(n) = value.as_u64() {
        i128::from(n)
    } else {
        return "—".into();
    };
    let negative = signed < 0;
    let magnitude = signed.unsigned_abs();
    let sign = if negative { "-" } else { "" };
    if exact || magnitude < 1_000 {
        return format!("{sign}{}", grouped_unsigned(magnitude));
    }
    const UNITS: &[(u128, &str)] = &[
        (1_000, "K"),
        (1_000_000, "M"),
        (1_000_000_000, "B"),
        (1_000_000_000_000, "T"),
    ];
    let mut index = UNITS
        .iter()
        .rposition(|(divisor, _)| magnitude >= *divisor)
        .unwrap_or(0);
    loop {
        let (divisor, suffix) = UNITS[index];
        let scaled = (magnitude * 100 + divisor / 2) / divisor;
        if scaled >= 100_000 && index + 1 < UNITS.len() {
            index += 1;
            continue;
        }
        let approx = if magnitude * 100 == scaled * divisor {
            ""
        } else {
            "~"
        };
        let fraction = match scaled % 100 {
            0 => String::new(),
            n if n % 10 == 0 => format!(".{}", n / 10),
            n => format!(".{n:02}"),
        };
        return format!(
            "{approx}{sign}{}{fraction}{suffix}",
            grouped_unsigned(scaled / 100)
        );
    }
}

// Quota quantities deliberately use the exact form, not the count-mode toggle.
fn number(value: Option<&Value>) -> String {
    count(value, true)
}

fn cost(value: &Value) -> String {
    let Some(costs) = value.get("costs").and_then(Value::as_array) else {
        return "—".into();
    };
    let parts: Vec<_> = costs
        .iter()
        .filter_map(|c| {
            let amount = c
                .get("amount")
                .and_then(Value::as_f64)
                .filter(|n| n.is_finite())?;
            let currency = c.get("currency").and_then(Value::as_str).map(clean)?;
            Some(if amount != 0.0 && amount.abs() < 0.0001 {
                format!("{currency} {amount:.9}")
            } else {
                format!("{currency} {amount:.4}")
            })
        })
        .collect();
    if parts.is_empty() {
        "—".into()
    } else {
        parts.join(" / ")
    }
}

fn decimal(value: Option<&Value>) -> String {
    value
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(|n| {
            // Avoid hundreds of digits for abnormal finite floating values.
            if n >= 1.0e12 {
                format!("{n:.2e}")
            } else {
                format!("{n:.2}")
            }
        })
        .unwrap_or_else(|| "—".into())
}

fn quota_quantity_some(value: &Value) -> Option<String> {
    value.is_number().then(|| quota_quantity(Some(value)))
}

fn quota_quantity(value: Option<&Value>) -> String {
    let Some(value) = value else {
        return "—".into();
    };
    if value.as_i64().is_some() {
        return number(Some(value));
    }
    if let Some(integer) = value.as_u64() {
        return integer.to_string();
    }
    value
        .as_f64()
        .filter(|n| n.is_finite())
        .map(|n| {
            let raw = if n.fract() == 0.0 && n.abs() < 1.0e15 {
                format!("{n:.0}")
            } else {
                n.to_string()
            };
            if let Some((whole, fraction)) = raw.split_once('.')
                && let Ok(integer) = whole.parse::<i64>()
            {
                if whole == "-0" {
                    format!("-0.{fraction}")
                } else {
                    format!("{}.{}", number(Some(&Value::from(integer))), fraction)
                }
            } else if let Ok(integer) = raw.parse::<i64>() {
                number(Some(&Value::from(integer)))
            } else {
                raw
            }
        })
        .unwrap_or_else(|| "—".into())
}

/// Rolling windows are reported event counts, not all HTTP requests or an
/// extrapolated rate. Preserve missing fields as unavailable.
fn rate_lines(rates: Option<&Value>, width: usize, exact: bool) -> Vec<String> {
    let Some(windows) = rates
        .and_then(|v| v.get("windows"))
        .and_then(Value::as_array)
    else {
        return vec!["Rolling reported counts: unavailable".into()];
    };
    let mut lines = Vec::new();
    for (id, default_label) in [
        ("all", "All"),
        ("minute", "1m"),
        ("hour", "1h"),
        ("day", "24h"),
        ("week", "7d"),
        ("month", "30d"),
    ] {
        let Some(window) = windows
            .iter()
            .find(|w| w.get("id").and_then(Value::as_str) == Some(id))
        else {
            lines.push(format!("{default_label}: —"));
            continue;
        };
        let label = match window.get("duration_seconds").and_then(Value::as_u64) {
            Some(60) => "1m".to_owned(),
            Some(3600) => "1h".to_owned(),
            Some(86400) => "24h".to_owned(),
            Some(604800) => "7d".to_owned(),
            Some(2592000) => "30d".to_owned(),
            Some(n) => format!("{n}s"),
            None => default_label.into(),
        };
        let totals = window.get("totals").unwrap_or(&Value::Null);
        let requests = count(totals.get("request_count"), exact);
        let tokens = count(totals.get("total_tokens"), exact);
        let estimated = cost(totals);
        let combined = format!("{label}: {requests} req / {tokens} tok · est {estimated}");
        if combined.chars().count() <= width {
            lines.push(combined);
        } else {
            lines.push(format!("{label} requests: {requests}"));
            lines.push(format!("  tokens: {tokens}"));
            lines.push(format!("  est: {estimated}"));
        }
    }
    lines
}

const RATE_TABLE_HEADERS: [&str; 4] = ["Window", "Requests", "Tokens", "Est. cost"];

fn rate_table_rows(rates: Option<&Value>, exact: bool) -> Option<Vec<[String; 4]>> {
    let windows = rates
        .and_then(|value| value.get("windows"))
        .and_then(Value::as_array)?;
    Some(
        [
            ("all", "All"),
            ("minute", "1m"),
            ("hour", "1h"),
            ("day", "24h"),
            ("week", "7d"),
            ("month", "30d"),
        ]
        .into_iter()
        .map(|(id, default_label)| {
            let Some(window) = windows
                .iter()
                .find(|window| window.get("id").and_then(Value::as_str) == Some(id))
            else {
                return [default_label.to_owned(), "—".into(), "—".into(), "—".into()];
            };
            let period = if id == "all" {
                "All".to_owned()
            } else {
                match window.get("duration_seconds").and_then(Value::as_u64) {
                    Some(60) => "1m".to_owned(),
                    Some(3600) => "1h".to_owned(),
                    Some(86400) => "24h".to_owned(),
                    Some(604800) => "7d".to_owned(),
                    Some(2592000) => "30d".to_owned(),
                    Some(seconds) => format!("{seconds}s"),
                    None => default_label.to_owned(),
                }
            };
            let totals = window.get("totals").unwrap_or(&Value::Null);
            [
                period,
                count(totals.get("request_count"), exact),
                count(totals.get("total_tokens"), exact),
                cost(totals),
            ]
        })
        .collect(),
    )
}

fn rate_table_widths(rows: &[[String; 4]]) -> [u16; 4] {
    std::array::from_fn(|column| {
        let width = rows
            .iter()
            .map(|row| row[column].chars().count())
            .max()
            .unwrap_or_default()
            .max(RATE_TABLE_HEADERS[column].chars().count());
        u16::try_from(width).unwrap_or(u16::MAX)
    })
}

fn rate_table_total_width(rows: &[[String; 4]]) -> u16 {
    // Three one-cell column gaps plus the panel's left/right borders.
    rate_table_widths(rows)
        .into_iter()
        .fold(5u16, u16::saturating_add)
}

fn wrap_physical_lines(lines: Vec<String>, width: usize) -> Vec<String> {
    let mut wrapped = Vec::new();
    for line in lines {
        // Generated punctuation is single-width. For unusual external Unicode
        // text, use a conservative half width to accommodate wide glyphs.
        let chunk = if line.chars().all(|c| c.is_ascii() || matches!(c, '—' | '·')) {
            width.max(1)
        } else {
            (width / 2).max(1)
        };
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            wrapped.push(String::new());
        }
        for part in chars.chunks(chunk) {
            wrapped.push(part.iter().collect());
        }
    }
    wrapped
}

fn panel(title: &str) -> Block<'_> {
    Block::default()
        .borders(Borders::ALL)
        .title(format!(" {title} "))
        .border_style(Style::default().fg(MUTED))
}

pub fn render(frame: &mut Frame<'_>, view: &View<'_>) {
    let area = frame.area();
    if area.width < 42 || area.height < 10 {
        frame.render_widget(
            Paragraph::new("Terminal too small. Resize to at least 42 × 10.\nq: quit")
                .wrap(Wrap { trim: false }),
            area,
        );
        return;
    }
    let parts = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2),
            Constraint::Length(3),
            Constraint::Min(1),
            Constraint::Length(2),
        ])
        .split(area);
    let mut header = vec![Line::from(vec![
        Span::styled(
            " COPILOT MONITOR ",
            Style::default()
                .fg(Color::Black)
                .bg(ACCENT)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(
            "  {}  {}   {}",
            if view.exact_counts {
                "EXACT"
            } else {
                "K/M (~ rounded)"
            },
            endpoint_label(view.endpoint),
            clean(view.period)
        )),
    ])];
    let mode = if view.paused { "PAUSED" } else { "AUTO" };
    header.push(Line::from(format!(
        " {mode} · {} · updated {}",
        clean(view.status),
        clean(view.last_updated)
    )));
    frame.render_widget(Paragraph::new(header), parts[0]);
    let tab = view.tab.min(5);
    let labels = if area.width < 48 {
        ["1:O", "2:Q", "3:M", "4:R", "5:S", "6:C"]
    } else {
        [
            "Overview", "Quota", "Models", "Requests", "Sessions", "Catalog",
        ]
    };
    frame.render_widget(
        Tabs::new(labels)
            .block(panel("Views"))
            .select(tab)
            .highlight_style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD))
            .divider("  "),
        parts[1],
    );
    match tab {
        0 => overview(frame, parts[2], view),
        1 => quota(frame, parts[2], view),
        2 => models(frame, parts[2], view),
        3 => events(frame, parts[2], view),
        4 => sessions(frame, parts[2], view),
        _ => catalog_ui::render(
            frame,
            parts[2],
            &catalog_ui::CatalogView {
                models: view.catalog,
                summary: view.summary,
                selected: view.catalog_selected,
                sort_label: view.catalog_sort_label,
                sort_key: view.catalog_sort_key,
                detail_scroll: view.catalog_detail_scroll,
                status: view.catalog_status,
                exact_counts: view.exact_counts,
                filter: view.catalog_filter,
                filter_prompt: view.catalog_filter_prompt,
            },
        ),
    }
    let controls = if view.tab == 1 {
        " c sync Codex  1–6 Tab  u units  b billing settings  p period  r refresh  space pause  q quit"
    } else if view.tab == 5 {
        " c sync Codex  s sort  o order  u units  ↑/↓ model  Home/End  PgUp/PgDn details  r refresh  q quit"
    } else if view.tab == 2 && view.show_model_detail {
        " c sync Codex  PgUp/PgDn scroll  d return  u units  q quit"
    } else if view.tab == 2 {
        " c sync Codex  d pricing  ↑/↓ model  u units  p period  r refresh  q quit"
    } else if view.tab == 3 && view.show_event_detail {
        " c sync Codex  ↑/↓ detail  u units  d return  ←/→ page  p period  r refresh  q quit"
    } else if view.tab == 3 && view.show_event_error {
        " c sync Codex  ↑/↓ PgUp/PgDn scroll  Enter/Esc close  q quit"
    } else if view.tab == 3 {
        " c sync Codex  1–6 Tab  u units  p period  r refresh  space pause  ↑/↓ scroll  Enter error  ←/→ page  d detail  q quit"
    } else {
        " c sync Codex  1–6 Tab  u units  p period  r refresh  space pause  ↑/↓ scroll  ←/→ page  q quit"
    };
    let footer = if let Some(error) = view.error {
        vec![
            Line::styled(
                format!(" {}", clean(error)),
                Style::default().fg(Color::Red),
            ),
            Line::styled(controls, Style::default().fg(MUTED)),
        ]
    } else {
        vec![
            Line::styled(controls, Style::default().fg(MUTED)),
            Line::styled(
                " ~ = rounded; counts are reported; costs are estimated, not bills.",
                Style::default().fg(MUTED),
            ),
        ]
    };
    frame.render_widget(Paragraph::new(footer), parts[3]);
    if view.confirm_billing {
        let width = area.width.min(82);
        let height = area.height.min(12);
        let popup = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new("Open GitHub Copilot billing settings?\ny open / n cancel\nSelection changes are made by you in GitHub; this gateway does not switch automatically.\nhttps://github.com/settings/copilot/features")
                .block(panel("Confirm browser action"))
                .wrap(Wrap { trim: false }),
            popup,
        );
    }
    if view.show_event_error
        && let Some(event) = view
            .events
            .and_then(|events| events.get("items"))
            .and_then(Value::as_array)
            .and_then(|events| events.get(view.event_offset))
    {
        let width = area
            .width
            .saturating_sub(6)
            .clamp(24.min(area.width), area.width);
        let lines = event_error_lines(event, width.saturating_sub(2));
        let height = lines.len().saturating_add(2).clamp(5, 18);
        let popup = Rect::new(
            area.x + (area.width.saturating_sub(width)) / 2,
            area.y + (area.height.saturating_sub(height as u16)) / 2,
            width,
            height as u16,
        );
        let maximum = lines.len().saturating_sub(1);
        let scroll = u16::try_from(view.detail_scroll.min(maximum)).unwrap_or(u16::MAX);
        frame.render_widget(Clear, popup);
        frame.render_widget(
            Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
                .block(panel("Request error · Enter/Esc close"))
                .scroll((scroll, 0)),
            popup,
        );
    }
}

fn overview(frame: &mut Frame<'_>, area: Rect, view: &View<'_>) {
    let totals = view
        .summary
        .and_then(|s| s.get("totals"))
        .unwrap_or(&Value::Null);
    let rolling = rate_table_rows(view.rates, view.exact_counts);
    let rate_height = u16::try_from(
        rolling
            .as_ref()
            .map_or(3, |rows| rows.len().saturating_add(3)),
    )
    .unwrap_or(u16::MAX);
    let rate_too_wide = rolling
        .as_ref()
        .is_some_and(|rows| rate_table_total_width(rows) > area.width);
    if view.rates.is_some()
        && (rate_too_wide
            || area.height
                < 3u16
                    .saturating_add(4)
                    .saturating_add(rate_height)
                    .saturating_add(1))
    {
        frame.render_widget(
            Paragraph::new("Resize taller or wider to show overview and all rolling windows.")
                .block(panel("Overview"))
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    let parts = Layout::vertical([Constraint::Length(3), Constraint::Min(3)]).split(area);
    let cards = Layout::horizontal([
        Constraint::Percentage(25),
        Constraint::Percentage(25),
        Constraint::Percentage(25),
        Constraint::Percentage(25),
    ])
    .split(parts[0]);
    for (rect, label, value, color) in [
        (
            cards[0],
            "Requests",
            count(totals.get("request_count"), view.exact_counts),
            Color::Magenta,
        ),
        (
            cards[1],
            "Tokens",
            count(totals.get("total_tokens"), view.exact_counts),
            ACCENT,
        ),
        (
            cards[2],
            "Input / Output",
            format!(
                "{} / {}",
                count(totals.get("input_tokens"), view.exact_counts),
                count(totals.get("output_tokens"), view.exact_counts)
            ),
            Color::Green,
        ),
        (cards[3], "Estimated", cost(totals), Color::Yellow),
    ] {
        frame.render_widget(
            Paragraph::new(value)
                .style(Style::default().fg(color).add_modifier(Modifier::BOLD))
                .block(panel(label)),
            rect,
        );
    }
    let body = Layout::vertical([
        Constraint::Length(4),
        Constraint::Length(rate_height),
        Constraint::Min(1),
    ])
    .split(parts[1]);
    let cache_table = Table::new(
        [Row::new([
            count(totals.get("cache_read_input_tokens"), view.exact_counts),
            count(totals.get("cache_creation_input_tokens"), view.exact_counts),
            count(totals.get("total_nano_aiu"), view.exact_counts),
        ])],
        [
            Constraint::Percentage(34),
            Constraint::Percentage(34),
            Constraint::Percentage(32),
        ],
    )
    .header(
        Row::new(["Cache read", "Cache write", "Nano-AIU"])
            .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
    )
    .column_spacing(1)
    .block(panel("Cache & Copilot"));
    frame.render_widget(cache_table, body[0]);
    if let Some(rows) = rolling {
        let widths = rate_table_widths(&rows);
        let table = Table::new(
            rows.into_iter().map(Row::new),
            widths.map(Constraint::Length),
        )
        .header(
            Row::new(RATE_TABLE_HEADERS)
                .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
        )
        .column_spacing(1)
        .block(panel("Rolling reported counts · costs estimated"));
        frame.render_widget(table, body[1]);
    } else {
        frame.render_widget(
            Paragraph::new("Rolling reported counts: unavailable")
                .block(panel("Rolling reported counts · costs estimated")),
            body[1],
        );
    }
    let values: Vec<u64> = view
        .daily
        .and_then(|v| v.get("days"))
        .and_then(Value::as_array)
        .map(|days| {
            days.iter()
                .rev()
                .take(180)
                .rev()
                .filter_map(|day| day.pointer("/totals/total_tokens").and_then(Value::as_u64))
                .collect()
        })
        .unwrap_or_default();
    if values.is_empty() {
        frame.render_widget(
            Paragraph::new("No daily usage reported yet.").block(panel("Daily tokens")),
            body[2],
        );
    } else {
        frame.render_widget(
            Sparkline::default()
                .data(&values)
                .style(Style::default().fg(ACCENT))
                .block(panel("Daily tokens · oldest → newest")),
            body[2],
        );
    }
}

fn quota_runout_basis(window: &Value, estimate: &str) -> Option<String> {
    let span_ms = window
        .get("runoutEstimateSampleSpanMs")
        .and_then(Value::as_i64)
        .filter(|span| *span > 0)?;
    let sample_count = window
        .get("runoutEstimateSampleCount")
        .and_then(Value::as_u64)?;
    if sample_count == 0 {
        return None;
    }
    let span = format_quota_sample_span(span_ms);
    let sample_word = if sample_count == 1 {
        "sample"
    } else {
        "samples"
    };
    if estimate.starts_with('~') || matches!(estimate, "<1m" | ">10y") {
        Some(format!("based on {span} ({sample_count} {sample_word})"))
    } else {
        Some(format!("history: {span} ({sample_count} {sample_word})"))
    }
}

#[derive(Clone, Copy)]
struct QuotaPeriodProgress {
    ratio: f64,
    elapsed_days: i64,
    total_days: i64,
}

fn quota_period_progress(reset_at: i64, now_seconds: i64) -> Option<QuotaPeriodProgress> {
    let reset = Utc.timestamp_opt(reset_at, 0).single()?;
    // GitHub currently reports the next reset, but not the start of this quota
    // period. Estimate a monthly cycle from one calendar month before reset.
    let period_start = reset.checked_sub_months(Months::new(1))?;
    let period_seconds = reset.timestamp().checked_sub(period_start.timestamp())?;
    if period_seconds <= 0 {
        return None;
    }
    let elapsed_seconds = now_seconds
        .saturating_sub(period_start.timestamp())
        .clamp(0, period_seconds);
    let total_days = (period_seconds + 24 * 60 * 60 - 1) / (24 * 60 * 60);
    Some(QuotaPeriodProgress {
        ratio: elapsed_seconds as f64 / period_seconds as f64,
        elapsed_days: elapsed_seconds / (24 * 60 * 60),
        total_days,
    })
}

fn quota_period_label(progress: QuotaPeriodProgress) -> String {
    format!(
        "~{}/{}d elapsed",
        progress.elapsed_days, progress.total_days
    )
}

fn quota_runout_period_ratio(reset_at: i64, estimate: &str, now_seconds: i64) -> Option<f64> {
    let eta_seconds = if estimate == "<1m" {
        Some(60)
    } else {
        parse_runout_eta_seconds(estimate)
    };
    let eta_seconds = eta_seconds?;
    let runout_at = now_seconds.saturating_add(eta_seconds);
    if runout_at > reset_at {
        return None;
    }
    let progress = quota_period_progress(reset_at, runout_at)?;
    Some(progress.ratio)
}

struct QuotaRefreshForecast {
    detail: String,
    compact: String,
}

fn quota_refresh_forecast(
    window: &Value,
    estimate: &str,
    now_seconds: i64,
) -> QuotaRefreshForecast {
    let unlimited = window
        .get("unlimited")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || estimate == "unlimited";
    if unlimited {
        return QuotaRefreshForecast {
            detail: "Unlimited quota; it will not run out before refresh.".into(),
            compact: "unlimited".into(),
        };
    }
    if estimate == "already depleted" {
        return QuotaRefreshForecast {
            detail: "Quota is already depleted.".into(),
            compact: "already depleted".into(),
        };
    }

    let reset_at = window.get("resetAt").and_then(Value::as_i64);
    let Some(reset_at) = reset_at else {
        return QuotaRefreshForecast {
            detail: format!("Cannot compare ETA {estimate} with refresh: reset time not reported."),
            compact: "reset unknown".into(),
        };
    };
    let Some(reset_date) = Local.timestamp_opt(reset_at, 0).single() else {
        return QuotaRefreshForecast {
            detail: format!("Cannot compare ETA {estimate} with refresh: invalid reset time."),
            compact: "invalid reset".into(),
        };
    };
    if reset_at <= now_seconds {
        return QuotaRefreshForecast {
            detail: format!(
                "Quota refresh is due or past ({})—waiting for a fresh quota reading.",
                reset_date.format("%Y-%m-%d %H:%M")
            ),
            compact: "refresh due".into(),
        };
    }
    let reset_label = reset_date.format("%Y-%m-%d %H:%M").to_string();
    let refresh_delta = reset_at.saturating_sub(now_seconds);

    if estimate == "collecting samples" {
        return QuotaRefreshForecast {
            detail: format!(
                "Cannot tell whether quota will last to refresh at {reset_label}: collecting usage samples."
            ),
            compact: "collecting samples".into(),
        };
    }
    if estimate == "no drawdown" {
        return QuotaRefreshForecast {
            detail: format!(
                "No runout is currently projected before refresh at {reset_label}; no recent drawdown was observed."
            ),
            compact: "no drawdown".into(),
        };
    }
    if estimate == "unavailable" {
        return QuotaRefreshForecast {
            detail: format!(
                "Cannot assess runout before refresh at {reset_label}: ETA unavailable."
            ),
            compact: "ETA unavailable".into(),
        };
    }
    if estimate == ">10y" {
        let ten_years = 10 * 365 * 24 * 60 * 60;
        return if refresh_delta <= ten_years {
            QuotaRefreshForecast {
                detail: format!(
                    "No runout is projected before refresh at {reset_label} (current ETA is over 10 years)."
                ),
                compact: "after refresh (ETA >10y)".into(),
            }
        } else {
            QuotaRefreshForecast {
                detail: format!(
                    "Current ETA is over 10 years; it cannot be compared reliably with distant refresh at {reset_label}."
                ),
                compact: "ETA >10y".into(),
            }
        };
    }
    if estimate == "<1m" {
        return if refresh_delta > 60 {
            QuotaRefreshForecast {
                detail: format!(
                    "Projected to run out within 1 minute, before quota refresh at {reset_label}."
                ),
                compact: "runs out <1m".into(),
            }
        } else {
            QuotaRefreshForecast {
                detail: format!(
                    "ETA is under 1 minute and quota refreshes at {reset_label}; depletion may occur just before refresh."
                ),
                compact: "ETA <1m near refresh".into(),
            }
        };
    }

    let Some(eta_seconds) = parse_runout_eta_seconds(estimate) else {
        return QuotaRefreshForecast {
            detail: format!("Cannot compare ETA {estimate} with refresh at {reset_label}."),
            compact: format!("ETA {estimate}; comparison unavailable"),
        };
    };
    let runout_at = now_seconds.saturating_add(eta_seconds);
    let Some(runout_date) = Local.timestamp_opt(runout_at, 0).single() else {
        return QuotaRefreshForecast {
            detail: format!("Cannot compare ETA {estimate} with refresh at {reset_label}."),
            compact: format!("ETA {estimate}; comparison unavailable"),
        };
    };
    let runout_label = runout_date.format("%Y-%m-%d %H:%M").to_string();
    if runout_at <= reset_at {
        QuotaRefreshForecast {
            detail: format!(
                "Projected to run out before quota refresh at {runout_label} (refresh {reset_label}; current ETA {estimate})."
            ),
            compact: format!("runs out ~{} before refresh", runout_date.format("%H:%M")),
        }
    } else {
        QuotaRefreshForecast {
            detail: format!(
                "No runout is projected before refresh at {reset_label}; current ETA {estimate} points to {runout_label}."
            ),
            compact: format!("after refresh (ETA {estimate})"),
        }
    }
}

fn parse_runout_eta_seconds(estimate: &str) -> Option<i64> {
    let estimate = estimate.strip_prefix('~')?;
    let mut total = 0i64;
    for component in estimate.split_whitespace() {
        let (amount, unit) = component.split_at(component.len().checked_sub(1)?);
        let amount = amount.parse::<i64>().ok()?;
        if amount < 0 {
            return None;
        }
        let multiplier = match unit {
            "m" => 60,
            "h" => 60 * 60,
            "d" => 24 * 60 * 60,
            _ => return None,
        };
        total = total.checked_add(amount.checked_mul(multiplier)?)?;
    }
    (total > 0).then_some(total)
}

fn format_quota_sample_span(span_ms: i64) -> String {
    let minutes = span_ms.max(0) / 60_000;
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes < 24 * 60 {
        format!("{}h {}m", minutes / 60, minutes % 60)
    } else {
        format!("{}d {}h", minutes / (24 * 60), (minutes / 60) % 24)
    }
}

fn quota(frame: &mut Frame<'_>, area: Rect, view: &View<'_>) {
    let Some(windows) = view
        .quota
        .and_then(|q| q.get("windows"))
        .and_then(Value::as_array)
    else {
        frame.render_widget(
            Paragraph::new("No quota data available. Check sign-in and connection.")
                .block(panel("Copilot quota"))
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    };
    if windows.is_empty() {
        frame.render_widget(
            Paragraph::new("GitHub reported no quota windows.").block(panel("Copilot quota")),
            area,
        );
        return;
    }
    let block = panel("Copilot quota · GitHub reported");
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let width = usize::from(inner.width);
    let token_based = view
        .quota
        .and_then(|quota| quota.get("tokenBasedBilling"))
        .and_then(Value::as_bool)
        == Some(true);
    let now_seconds = Utc::now().timestamp();
    let mut groups = Vec::new();
    for window in windows {
        let unlimited = window
            .get("unlimited")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let used = window
            .get("usedPercent")
            .and_then(Value::as_f64)
            .filter(|v| v.is_finite());
        let name = text(window, "name");
        let reset = window
            .get("resetDate")
            .and_then(Value::as_str)
            .map(clean)
            .filter(|value| !value.trim().is_empty())
            .or_else(|| {
                window
                    .get("resetAt")
                    .and_then(Value::as_i64)
                    .and_then(|seconds| Local.timestamp_opt(seconds, 0).single())
                    .map(|date| date.format("%Y-%m-%d %H:%M").to_string())
            })
            .unwrap_or_else(|| "—".into());
        // The upstream compatibility projection calls these "requests" even
        // for token-based billing. Avoid asserting unverified unit semantics.
        let unit = if token_based {
            "units".to_owned()
        } else {
            window
                .get("unit")
                .and_then(Value::as_str)
                .map(clean)
                .filter(|value| !value.trim().is_empty())
                .unwrap_or_else(|| "unit not reported".into())
        };
        let limit = if unlimited && window.get("limit").is_none_or(Value::is_null) {
            "Unlimited".to_owned()
        } else {
            quota_quantity(window.get("limit"))
        };
        let reported_quota = quota_quantity(window.get("reportedQuotaRemaining"));
        // GitHub reports an integer `remaining` plus a more precise
        // `quota_remaining`. Prefer the precise value in the single display
        // line rather than presenting both as if they were separate balances.
        let remaining = if reported_quota != "—" {
            reported_quota
        } else {
            quota_quantity(window.get("remaining"))
        };
        let runout = window
            .get("runoutEstimate")
            .and_then(Value::as_str)
            .unwrap_or("unavailable");
        let forecast = quota_refresh_forecast(window, runout, now_seconds);
        let basis = quota_runout_basis(window, runout)
            .map(|basis| format!(" · {basis}"))
            .unwrap_or_default();
        let remaining_line = if unlimited {
            format!("Remaining: {remaining}")
        } else {
            format!("Remaining: {remaining} · ETA: {runout}{basis}")
        };
        let forecast_line = if width >= 90 {
            format!("Forecast vs refresh: {}", forecast.detail)
        } else {
            format!("Forecast: {}", forecast.compact)
        };
        let previous_periods = window
            .get("previousPeriods")
            .and_then(Value::as_array)
            .map(|periods| {
                periods
                    .iter()
                    .take(6)
                    .filter_map(|period| {
                        let reset_at = period.get("resetAt")?.as_i64()?;
                        let reset = Utc.timestamp_opt(reset_at, 0).single()?.format("%Y-%m-%d");
                        let used = period.get("used").and_then(quota_quantity_some);
                        let limit = period.get("limit").and_then(quota_quantity_some);
                        let percentage = period
                            .get("usedPercent")
                            .and_then(Value::as_f64)
                            .filter(|value| value.is_finite());
                        let used_line = match (used, limit) {
                            (Some(used), Some(limit)) => format!("{used} / {limit}"),
                            (Some(used), None) => used,
                            _ => "—".into(),
                        };
                        let percent_line = percentage
                            .map(|value| format!("{value:.1}%"))
                            .unwrap_or_else(|| "—".into());
                        Some(format!(
                            "  {reset} · {used_line} used · {percent_line} of quota"
                        ))
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let mut lines = vec![
            format!("{unit} · reset: {reset}"),
            format!(
                "Used (derived): {} / Limit: {limit}",
                quota_quantity(window.get("used"))
            ),
            remaining_line,
            forecast_line,
        ];
        if !previous_periods.is_empty() {
            lines.push("Previous periods (newest first):".into());
            lines.extend(previous_periods);
        }
        let lines = wrap_physical_lines(lines, width);
        let period_progress = if !unlimited && used.is_some() {
            window
                .get("resetAt")
                .and_then(Value::as_i64)
                .and_then(|reset_at| quota_period_progress(reset_at, now_seconds))
        } else {
            None
        };
        let period_label = period_progress.and_then(|progress| {
            let reset_at = window.get("resetAt")?.as_i64()?;
            Some((
                progress,
                quota_period_label(progress),
                quota_runout_period_ratio(reset_at, runout, now_seconds),
            ))
        });
        groups.push((name, lines, unlimited, used, period_label));
    }
    let compact_required = groups
        .iter()
        .map(|(_, lines, unlimited, _, period)| {
            let period_height = if period.is_some() { 3 } else { 0 };
            lines
                .len()
                .saturating_add(usize::from(!*unlimited))
                .saturating_add(period_height)
        })
        .sum::<usize>()
        + usize::from(token_based);
    let boxed_required = groups
        .iter()
        .map(|(_, lines, unlimited, used, period)| {
            let gauge_height = if *unlimited {
                0
            } else if used.is_some() {
                3
            } else {
                1
            };
            lines
                .len()
                .saturating_add(gauge_height)
                .saturating_add(if period.is_some() { 3 } else { 0 })
        })
        .sum::<usize>()
        + usize::from(token_based);
    let boxed_gauges = boxed_required <= usize::from(inner.height);
    if compact_required > usize::from(inner.height) {
        frame.render_widget(
            Paragraph::new("Resize taller or wider to show all quota counts and reset times.")
                .wrap(Wrap { trim: true }),
            inner,
        );
        return;
    }
    let mut constraints: Vec<_> = groups
        .iter()
        .flat_map(|(_, lines, unlimited, used, period)| {
            let gauge_height = if !*unlimited && boxed_gauges && used.is_some() {
                3
            } else {
                1
            };
            [
                Constraint::Length(u16::try_from(lines.len()).unwrap_or(u16::MAX)),
                Constraint::Length(gauge_height + if period.is_some() { 3 } else { 0 }),
            ]
        })
        .collect();
    if token_based {
        constraints.insert(0, Constraint::Length(1));
    }
    let areas = Layout::vertical(constraints).split(inner);
    if token_based {
        frame.render_widget(
            Paragraph::new("Token-based billing; unit unconfirmed."),
            areas[0],
        );
    }
    let start = usize::from(token_based);
    for (index, (name, lines, unlimited, used, period_progress)) in groups.into_iter().enumerate() {
        let section_lines = lines
            .into_iter()
            .enumerate()
            .map(|(line_index, line)| {
                if line_index == 0 {
                    Line::from(Span::styled(
                        format!("── {name} · {line}"),
                        Style::default().fg(ACCENT).add_modifier(Modifier::BOLD),
                    ))
                } else {
                    Line::from(line)
                }
            })
            .collect::<Vec<_>>();
        frame.render_widget(Paragraph::new(section_lines), areas[start + index * 2]);
        let gauge_area = areas[start + index * 2 + 1];
        let usage_height = if boxed_gauges && !unlimited && used.is_some() {
            3
        } else {
            1
        };
        let (usage_area, period_area) = if period_progress.is_some() {
            let split = Layout::vertical([Constraint::Length(usage_height), Constraint::Length(3)])
                .split(gauge_area);
            (split[0], Some(split[1]))
        } else {
            (gauge_area, None)
        };
        if unlimited {
            frame.render_widget(Paragraph::new("Unlimited"), usage_area);
        } else if let Some(used) = used {
            let clamped = used.clamp(0.0, 100.0);
            let color = if used >= 90.0 {
                Color::Red
            } else if used >= 75.0 {
                Color::Yellow
            } else {
                Color::Green
            };
            frame.render_widget(
                Gauge::default()
                    .block(if boxed_gauges {
                        panel("Usage")
                    } else {
                        Block::default()
                    })
                    .style(Style::default().bg(Color::Reset))
                    .gauge_style(Style::default().fg(color).bg(Color::Reset))
                    .ratio(clamped / 100.0)
                    .label(Span::styled(
                        format!("{used:.1}% used"),
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )),
                usage_area,
            );
        } else {
            frame.render_widget(Paragraph::new("Percentage: —"), usage_area);
        }
        if let (Some((progress, period_label, runout_ratio)), Some(period_area)) =
            (period_progress, period_area)
        {
            let title = if runout_ratio.is_some() {
                "Quota period · elapsed → projected depletion"
            } else {
                "Quota period"
            };
            frame.render_widget(panel(title), period_area);
            let inner_period_area = Rect {
                x: period_area.x.saturating_add(1),
                y: period_area.y.saturating_add(1),
                width: period_area.width.saturating_sub(2),
                height: 1,
            };
            if let Some(runout_ratio) = runout_ratio {
                frame.render_widget(
                    Gauge::default()
                        .style(Style::default().bg(Color::Reset))
                        .gauge_style(Style::default().fg(QUOTA_DEPLETION).bg(Color::Reset))
                        .ratio(runout_ratio),
                    inner_period_area,
                );
            }
            frame.render_widget(
                Gauge::default()
                    .style(Style::default().bg(Color::Reset))
                    .gauge_style(Style::default().fg(ACCENT).bg(Color::Reset))
                    .ratio(progress.ratio)
                    .label(Span::styled(
                        period_label,
                        Style::default()
                            .fg(Color::Black)
                            .bg(Color::White)
                            .add_modifier(Modifier::BOLD),
                    )),
                inner_period_area,
            );
        }
    }
}

fn models(frame: &mut Frame<'_>, area: Rect, view: &View<'_>) {
    let rows = view
        .summary
        .and_then(|s| s.get("byModel"))
        .and_then(Value::as_array);
    let Some(rows) = rows else {
        frame.render_widget(
            Paragraph::new("Waiting for usage data…").block(panel("Models")),
            area,
        );
        return;
    };
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No models recorded for this period.").block(panel("Models")),
            area,
        );
        return;
    }
    let offset = view.model_offset.min(rows.len().saturating_sub(1));
    if view.show_model_detail {
        catalog_ui::render_usage_details(
            frame,
            area,
            &rows[offset],
            view.catalog,
            view.model_detail_scroll,
            view.exact_counts,
        );
        return;
    }
    let columns = [
        ("Requests", "request_count"),
        ("Input", "input_tokens"),
        ("Output", "output_tokens"),
        ("Cache read", "cache_read_input_tokens"),
        ("Cache write", "cache_creation_input_tokens"),
        ("Total", "total_tokens"),
    ];
    let widths: Vec<usize> = columns
        .iter()
        .map(|(label, key)| {
            rows.iter()
                .map(|m| count(m.get(*key), view.exact_counts).len())
                .max()
                .unwrap_or(0)
                .max(label.len())
        })
        .collect();
    let cost_width = rows
        .iter()
        .map(cost)
        .map(|s| s.len())
        .max()
        .unwrap_or(0)
        .max("Est. cost".len());
    let ref_width = rows
        .iter()
        .map(|m| catalog_ui::reference_output(view.catalog, m).len())
        .max()
        .unwrap_or(0)
        .max("GH default out cr/1M".len());
    let aiu_width = rows
        .iter()
        .map(|m| catalog_ui::aiu(m.get("total_nano_aiu")).len())
        .max()
        .unwrap_or(0)
        .max("AIU (partial?)".len());
    let ttft_width = rows
        .iter()
        .map(|m| decimal(m.get("average_first_token_ms")).len())
        .max()
        .unwrap_or(0)
        .max("Avg TTFT ms".len());
    let speed_width = rows
        .iter()
        .map(|m| decimal(m.get("output_tokens_per_second")).len())
        .max()
        .unwrap_or(0)
        .max("Output tok/s".len());
    let required = 12usize
        + widths.iter().sum::<usize>()
        + cost_width
        + ref_width
        + aiu_width
        + ttft_width
        + speed_width
        + 11
        + 2;
    let wide = usize::from(area.width) >= required;
    let visible = if wide {
        usize::from(area.height.saturating_sub(3))
    } else {
        1
    };
    let shown = visible.min(rows.len().saturating_sub(offset));
    let title = if shown == 0 {
        "Model breakdown".into()
    } else {
        format!(
            "Model breakdown · {}–{} / {} · d pricing",
            offset + 1,
            offset + shown,
            rows.len()
        )
    };
    if !wide {
        let model = &rows[offset];
        let mut lines = vec![format!("Model: {}", text(model, "model"))];
        if area.width >= 80 {
            for pair in columns.chunks(2) {
                lines.push(
                    pair.iter()
                        .map(|(label, key)| {
                            format!("{label}: {}", count(model.get(*key), view.exact_counts))
                        })
                        .collect::<Vec<_>>()
                        .join("    "),
                );
            }
        } else {
            lines.extend(columns.iter().map(|(label, key)| {
                format!("{label}: {}", count(model.get(*key), view.exact_counts))
            }));
        }
        lines.push(format!("Estimated cost: {}", cost(model)));
        let price = format!(
            "GH default out cr/1M: {}",
            catalog_ui::reference_output(view.catalog, model)
        );
        let aiu = format!(
            "AIU (partial?): {}",
            catalog_ui::aiu(model.get("total_nano_aiu"))
        );
        let timing = format!(
            "Avg TTFT ms: {}",
            decimal(model.get("average_first_token_ms"))
        );
        let speed = format!(
            "Output tok/s: {}",
            decimal(model.get("output_tokens_per_second"))
        );
        if area.width >= 80 {
            lines.push(format!("{price}    {aiu}"));
            lines.push(format!("{timing}    {speed}"));
        } else {
            lines.extend([price, aiu, timing, speed]);
        }
        let lines = wrap_physical_lines(lines, usize::from(area.width.saturating_sub(2)));
        if lines.len() > usize::from(area.height.saturating_sub(2)) {
            frame.render_widget(
                Paragraph::new("Resize taller or wider to show all model statistics.")
                    .block(panel(&title))
                    .wrap(Wrap { trim: true }),
                area,
            );
        } else {
            frame.render_widget(
                Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
                    .block(panel(&title)),
                area,
            );
        }
        return;
    }
    let items = rows
        .iter()
        .skip(offset)
        .take(visible)
        .enumerate()
        .map(|(index, m)| {
            let mut cells = vec![Cell::from(if index == 0 {
                format!("> {}", text(m, "model"))
            } else {
                text(m, "model")
            })];
            cells.extend(
                columns
                    .iter()
                    .map(|(_, key)| Cell::from(count(m.get(*key), view.exact_counts))),
            );
            cells.push(Cell::from(cost(m)));
            cells.push(Cell::from(catalog_ui::reference_output(view.catalog, m)));
            cells.push(Cell::from(catalog_ui::aiu(m.get("total_nano_aiu"))));
            cells.push(Cell::from(decimal(m.get("average_first_token_ms"))));
            cells.push(Cell::from(decimal(m.get("output_tokens_per_second"))));
            Row::new(cells).style(if index == 0 {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            })
        });
    let mut constraints = vec![Constraint::Min(12)];
    constraints.extend(
        widths
            .iter()
            .map(|w| Constraint::Length(u16::try_from(*w).unwrap_or(u16::MAX))),
    );
    constraints.extend(
        [cost_width, ref_width, aiu_width, ttft_width, speed_width]
            .into_iter()
            .map(|w| Constraint::Length(u16::try_from(w).unwrap_or(u16::MAX))),
    );
    let table = Table::new(items, constraints)
        .header(
            Row::new([
                "Model",
                "Requests",
                "Input",
                "Output",
                "Cache read",
                "Cache write",
                "Total",
                "Est. cost",
                "GH default out cr/1M",
                "AIU (partial?)",
                "Avg TTFT ms",
                "Output tok/s",
            ])
            .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
        )
        .column_spacing(1)
        .block(panel(&title));
    frame.render_widget(table, area);
}

/// Build physical lines once for consistent rendering and scroll bounds. The
/// detail object is deliberately never summed: provider fields may overlap.
fn event_detail_lines(event: &Value, exact: bool) -> Vec<String> {
    let outcome = text(event, "request_outcome");
    let mut lines = vec![
        format!("Outcome: {outcome}"),
        format!("Model: {}", text(event, "model")),
        format!("Endpoint: {}", text(event, "endpoint")),
        format!("Request ID: {}", text(event, "request_id")),
        "".into(),
    ];
    if outcome == "error" {
        lines.push("Error:".into());
        lines.push(format!(
            "  Code: {}",
            event
                .get("error_code")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .map(clean)
                .unwrap_or_else(|| "not reported".into())
        ));
        let error = event
            .get("error_message")
            .and_then(Value::as_str)
            .map(clean)
            .filter(|value| !value.is_empty());
        if let Some(error) = error {
            let wrapped = wrap_physical_lines(vec![format!("  Message: {error}")], 38);
            lines.extend(wrapped);
        } else {
            lines.push("  Message: not reported (including older rows).".into());
        }
        lines.push("".into());
    }
    lines.extend([
        format!("Input: {}", count(event.get("input_tokens"), exact)),
        format!("Output: {}", count(event.get("output_tokens"), exact)),
        format!(
            "Cache read: {}",
            count(event.get("cache_read_input_tokens"), exact)
        ),
        format!(
            "Cache write: {}",
            count(event.get("cache_creation_input_tokens"), exact)
        ),
        format!("Total: {}", count(event.get("total_tokens"), exact)),
        "".into(),
        "Provider-reported subcounts:".into(),
        "Overlapping; do not sum.".into(),
    ]);
    let mut details: Vec<_> = event
        .get("token_details")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|map| map.iter())
        .filter_map(|(key, value)| {
            let count = value.as_i64().filter(|n| *n >= 0)?;
            Some((clean(key), count))
        })
        .collect();
    details.sort_by(|a, b| a.0.cmp(&b.0));
    if details.is_empty() {
        lines.push("Not reported (including older rows).".into());
    } else {
        let omitted = details.len().saturating_sub(256);
        for (name, value) in details.into_iter().take(256) {
            // Names are normally ASCII field paths. Non-ASCII names use half
            // the minimum content width to accommodate double-width glyphs.
            let width = if name.is_ascii() { 38 } else { 19 };
            let chars: Vec<char> = name.chars().collect();
            if chars.is_empty() {
                lines.push("(unnamed field)".into());
            }
            for chunk in chars.chunks(width) {
                lines.push(chunk.iter().collect());
            }
            lines.push(format!("  {}", count(Some(&Value::from(value)), exact)));
        }
        if omitted > 0 {
            lines.push(format!("{omitted} additional fields not shown"));
        }
    }
    lines
}

pub(crate) fn event_error_lines(event: &Value, width: u16) -> Vec<String> {
    let code = event
        .get("error_code")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(clean)
        .unwrap_or_else(|| "not reported".into());
    let message = event
        .get("error_message")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(clean)
        .unwrap_or_else(|| "not reported (including older rows)".into());
    wrap_physical_lines(
        vec![format!("Code: {code}"), format!("Message: {message}")],
        usize::from(width.max(20)),
    )
}

/// Number of rendered detail lines for clamping keyboard scrolling.
pub(crate) fn event_detail_line_count(event: &Value) -> usize {
    event_detail_lines(event, false).len()
}

fn sessions(frame: &mut Frame<'_>, area: Rect, view: &View<'_>) {
    let rows = view
        .sessions
        .and_then(|s| s.get("items"))
        .and_then(Value::as_array);
    let Some(rows) = rows else {
        frame.render_widget(
            Paragraph::new("Waiting for session usage…").block(panel("Sessions")),
            area,
        );
        return;
    };
    let total_pages = view
        .sessions
        .and_then(|s| s.get("total_pages"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let offset = view.session_offset.min(rows.len().saturating_sub(1));
    let mut title = format!("Sessions · page {} / {}", view.session_page, total_pages);
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No reported usage sessions in this period.").block(panel(&title)),
            area,
        );
        return;
    }
    let selected = &rows[offset];
    // A previous fetch can complete after the selection changes. Never show
    // its data as if it belonged to the newly selected session.
    let selected_id = selected.get("session_id").and_then(Value::as_str);
    let scoped_rates = view.session_rates.filter(|r| {
        selected_id.is_some() && r.get("session_id").and_then(Value::as_str) == selected_id
    });
    let mut rolling = rate_lines(
        scoped_rates,
        usize::from(area.width.saturating_sub(2)),
        view.exact_counts,
    );
    if scoped_rates.is_none() {
        rolling = vec!["Session rates: unavailable".into()];
    }
    if selected
        .get("request_scoped_fallbacks")
        .and_then(Value::as_u64)
        .is_some_and(|count| count > 0)
    {
        rolling.insert(
            0,
            "Request-ID fallback; client session not established".into(),
        );
    }
    rolling = wrap_physical_lines(rolling, usize::from(area.width.saturating_sub(2)));
    let columns = [
        ("Requests", "request_count"),
        ("Input", "input_tokens"),
        ("Output", "output_tokens"),
        ("Cache read", "cache_read_input_tokens"),
        ("Cache write", "cache_creation_input_tokens"),
        ("Total", "total_tokens"),
    ];
    let widths: Vec<usize> = columns
        .iter()
        .map(|(label, key)| {
            rows.iter()
                .map(|row| count(row.get(*key), view.exact_counts).len())
                .max()
                .unwrap_or(0)
                .max(label.len())
        })
        .collect();
    let cost_width = rows
        .iter()
        .map(cost)
        .map(|s| s.len())
        .max()
        .unwrap_or(0)
        .max("Est. cost".len());
    let required = 16usize + widths.iter().sum::<usize>() + cost_width + 7 + 2;
    if usize::from(area.width) < required {
        title.push_str(&format!(" · {} / {}", offset + 1, rows.len()));
        let session = format!("Session: {}", text(selected, "session_id"));
        let mut lines: Vec<String> = Vec::new();
        // Wrap long IDs instead of silently showing the wrong/truncated session.
        let chunk = if session.is_ascii() {
            usize::from(area.width.saturating_sub(2)).max(1)
        } else {
            usize::from(area.width.saturating_sub(2)).max(1) / 2
        };
        let chars: Vec<char> = session.chars().collect();
        for part in chars.chunks(chunk.max(1)) {
            lines.push(part.iter().collect());
        }
        lines.extend(columns.iter().map(|(label, key)| {
            format!("{label}: {}", count(selected.get(*key), view.exact_counts))
        }));
        lines.push(format!("Estimated cost: {}", cost(selected)));
        lines.push("Rolling reported counts:".into());
        lines.extend(rolling);
        let lines = wrap_physical_lines(lines, usize::from(area.width.saturating_sub(2)));
        if lines.len() > usize::from(area.height.saturating_sub(2)) {
            frame.render_widget(
                Paragraph::new(
                    "Resize taller or wider to show all session counts and rolling windows.",
                )
                .block(panel(&title))
                .wrap(Wrap { trim: true }),
                area,
            );
        } else {
            frame.render_widget(
                Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
                    .block(panel(&title)),
                area,
            );
        }
        return;
    }
    let rates_height = u16::try_from(rolling.len().saturating_add(2)).unwrap_or(u16::MAX);
    if area.height < rates_height.saturating_add(5) {
        frame.render_widget(
            Paragraph::new("Resize taller to show session rows and rolling windows.")
                .block(panel(&title))
                .wrap(Wrap { trim: true }),
            area,
        );
        return;
    }
    let layout =
        Layout::vertical([Constraint::Min(5), Constraint::Length(rates_height)]).split(area);
    let visible = usize::from(layout[0].height.saturating_sub(3));
    let shown = visible.min(rows.len().saturating_sub(offset));
    if shown > 0 {
        title.push_str(&format!(
            " · {}–{} / {}",
            offset + 1,
            offset + shown,
            rows.len()
        ));
    }
    let items = rows
        .iter()
        .skip(offset)
        .take(visible)
        .enumerate()
        .map(|(index, row)| {
            let mut cells = vec![Cell::from(if index == 0 {
                format!("> {}", text(row, "session_id"))
            } else {
                text(row, "session_id")
            })];
            cells.extend(
                columns
                    .iter()
                    .map(|(_, key)| Cell::from(count(row.get(*key), view.exact_counts))),
            );
            cells.push(Cell::from(cost(row)));
            Row::new(cells).style(if index == 0 {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            })
        });
    let mut constraints = vec![Constraint::Min(16)];
    constraints.extend(
        widths
            .iter()
            .map(|w| Constraint::Length(u16::try_from(*w).unwrap_or(u16::MAX))),
    );
    constraints.push(Constraint::Length(
        u16::try_from(cost_width).unwrap_or(u16::MAX),
    ));
    let table = Table::new(items, constraints)
        .header(
            Row::new([
                "Session",
                "Requests",
                "Input",
                "Output",
                "Cache read",
                "Cache write",
                "Total",
                "Est. cost",
            ])
            .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
        )
        .column_spacing(1)
        .block(panel(&title));
    frame.render_widget(table, layout[0]);
    frame.render_widget(
        Paragraph::new(rolling.into_iter().map(Line::from).collect::<Vec<_>>())
            .block(panel("Selected session · rolling reported counts")),
        layout[1],
    );
}

fn events(frame: &mut Frame<'_>, area: Rect, view: &View<'_>) {
    let rows = view
        .events
        .and_then(|e| e.get("items"))
        .and_then(Value::as_array);
    let Some(rows) = rows else {
        frame.render_widget(
            Paragraph::new("Waiting for request events…").block(panel("Requests")),
            area,
        );
        return;
    };
    let total_pages = view
        .events
        .and_then(|e| e.get("total_pages"))
        .and_then(Value::as_u64)
        .unwrap_or(1);
    let mut title = format!("Requests · page {} / {}", view.page, total_pages);
    if rows.is_empty() {
        frame.render_widget(
            Paragraph::new("No reported usage events on this page.").block(panel(&title)),
            area,
        );
        return;
    }
    let offset = view.event_offset.min(rows.len().saturating_sub(1));
    if view.show_event_detail {
        let lines = event_detail_lines(&rows[offset], view.exact_counts);
        let maximum = lines.len().saturating_sub(1).min(u16::MAX as usize);
        let scroll = u16::try_from(view.detail_scroll.min(maximum)).unwrap_or(u16::MAX);
        let detail_title = format!(
            "Request details · {} / {} · d: list",
            offset + 1,
            rows.len()
        );
        let detail = Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
            .block(panel(&detail_title))
            .scroll((scroll, 0));
        frame.render_widget(detail, area);
        return;
    }
    // Fit every numeric value in full, or switch to one vertically arranged
    // request. This prevents a narrow terminal from silently clipping counts.
    let columns = [
        ("Input", "input_tokens"),
        ("Output", "output_tokens"),
        ("Cache read", "cache_read_input_tokens"),
        ("Cache write", "cache_creation_input_tokens"),
        ("Total", "total_tokens"),
    ];
    let widths: Vec<u16> = columns
        .iter()
        .map(|(label, key)| {
            let length = rows
                .iter()
                .map(|e| count(e.get(*key), view.exact_counts).len())
                .max()
                .unwrap_or(0)
                .max(label.len());
            u16::try_from(length).unwrap_or(u16::MAX)
        })
        .collect();
    // Fixed metadata columns, numeric columns, eight separators and borders.
    let required = 14u16 + 12 + 10 + 10 + widths.iter().sum::<u16>() + 8 + 2;
    let wide = area.width >= required;
    let visible = if wide {
        usize::from(area.height.saturating_sub(3))
    } else {
        1
    };
    let shown = visible.min(rows.len().saturating_sub(offset));
    if shown > 0 {
        title.push_str(&format!(
            " · {}–{} / {}",
            offset + 1,
            offset + shown,
            rows.len()
        ));
    }
    if !wide {
        // Header, tabs and footer consume seven terminal rows; this area needs
        // borders and six lines to show metadata plus all five token values.
        if area.height < 8 {
            frame.render_widget(
                Paragraph::new("Resize to at least 42 × 15 to show request token details.")
                    .block(panel(&title))
                    .wrap(Wrap { trim: true }),
                area,
            );
            return;
        }
        let event = &rows[offset];
        let time = event
            .get("created_at_ms")
            .and_then(Value::as_i64)
            .and_then(|ms| Local.timestamp_millis_opt(ms).single())
            .map(|dt| dt.format("%m-%d %H:%M:%S").to_string())
            .unwrap_or_else(|| "—".into());
        let heading = format!(
            "{} · {} · {} · {}",
            text(event, "model"),
            time,
            text(event, "endpoint"),
            text(event, "request_outcome")
        );
        let mut lines = vec![Line::styled(heading, Style::default().fg(ACCENT))];
        lines.extend(columns.iter().map(|(label, key)| {
            Line::from(format!(
                "{label}: {}",
                count(event.get(*key), view.exact_counts)
            ))
        }));
        if text(event, "request_outcome") == "error" {
            let error_lines = event_error_lines(event, area.width.saturating_sub(4));
            if error_lines.len() <= 2 {
                lines.extend(error_lines.into_iter().map(Line::from));
            }
        }
        frame.render_widget(Paragraph::new(lines).block(panel(&title)), area);
        return;
    }
    let items = rows
        .iter()
        .skip(offset)
        .take(visible)
        .enumerate()
        .map(|(index, e)| {
            let time = e
                .get("created_at_ms")
                .and_then(Value::as_i64)
                .and_then(|ms| Local.timestamp_millis_opt(ms).single())
                .map(|dt| dt.format("%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|| "—".into());
            let outcome = text(e, "request_outcome");
            let color = match outcome.as_str() {
                "error" => Color::Red,
                "cancelled" | "incomplete" => Color::Yellow,
                _ => Color::Green,
            };
            Row::new(vec![
                Cell::from(time),
                Cell::from(if index == 0 {
                    format!("> {}", text(e, "model"))
                } else {
                    text(e, "model")
                }),
                Cell::from(text(e, "endpoint")),
                Cell::from(count(e.get("input_tokens"), view.exact_counts)),
                Cell::from(count(e.get("output_tokens"), view.exact_counts)),
                Cell::from(count(e.get("cache_read_input_tokens"), view.exact_counts)),
                Cell::from(count(
                    e.get("cache_creation_input_tokens"),
                    view.exact_counts,
                )),
                Cell::from(count(e.get("total_tokens"), view.exact_counts)),
                Cell::from(outcome).style(Style::default().fg(color)),
            ])
            .style(if index == 0 {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            })
        });
    let table = Table::new(
        items,
        [
            Constraint::Length(14),
            Constraint::Min(12),
            Constraint::Length(10),
            Constraint::Length(widths[0]),
            Constraint::Length(widths[1]),
            Constraint::Length(widths[2]),
            Constraint::Length(widths[3]),
            Constraint::Length(widths[4]),
            Constraint::Length(10),
        ],
    )
    .header(
        Row::new([
            "Local time",
            "Model",
            "Endpoint",
            "Input",
            "Output",
            "Cache read",
            "Cache write",
            "Total",
            "Outcome",
        ])
        .style(Style::default().fg(ACCENT).add_modifier(Modifier::BOLD)),
    )
    .column_spacing(1)
    .block(panel(&title));
    let error_lines = (text(&rows[offset], "request_outcome") == "error")
        .then(|| event_error_lines(&rows[offset], area.width.saturating_sub(4)));
    if let Some(lines) = error_lines.filter(|lines| lines.len() <= 2) {
        let layout = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(2 + u16::try_from(lines.len()).unwrap_or(u16::MAX)),
        ])
        .split(area);
        frame.render_widget(table, layout[0]);
        frame.render_widget(
            Paragraph::new(lines.into_iter().map(Line::from).collect::<Vec<_>>())
                .block(panel("Request error")),
            layout[1],
        );
    } else {
        frame.render_widget(table, area);
    }
}

#[cfg(test)]
mod tests {
    use super::super::catalog::{PriceTier, VerifiedQuote};
    use super::*;
    use ratatui::{Terminal, backend::TestBackend};
    use serde_json::json;

    fn view<'a>(
        summary: &'a Value,
        daily: &'a Value,
        events: &'a Value,
        quota: &'a Value,
    ) -> View<'a> {
        View {
            endpoint: "http://secret:password@localhost:4141/path?api_key=bad",
            period: "today",
            tab: 0,
            summary: Some(summary),
            daily: Some(daily),
            events: Some(events),
            sessions: None,
            rates: None,
            session_rates: None,
            quota: Some(quota),
            status: "ok",
            page: 1,
            model_offset: 0,
            catalog: None,
            show_model_detail: false,
            model_detail_scroll: 0,
            catalog_selected: 0,
            catalog_sort_label: "output desc",
            catalog_sort_key: SortKey::Output,
            catalog_filter: "",
            catalog_filter_prompt: "Filter (press /)",
            catalog_detail_scroll: 0,
            catalog_status: "ok",
            event_offset: 0,
            session_page: 1,
            session_offset: 0,
            show_event_detail: false,
            show_event_error: false,
            detail_scroll: 0,
            confirm_billing: false,
            exact_counts: true,
            paused: false,
            last_updated: "now",
            error: None,
        }
    }
    fn render_text(terminal: &Terminal<TestBackend>) -> String {
        let b = terminal.backend().buffer();
        let mut result = String::new();
        for y in 0..b.area.height {
            for x in 0..b.area.width {
                result.push_str(b[(x, y)].symbol());
            }
            result.push('\n');
        }
        result
    }

    fn assert_high_contrast_label(terminal: &Terminal<TestBackend>, display: &str, label: &str) {
        let lines: Vec<_> = display.lines().collect();
        let row = lines
            .iter()
            .position(|line| line.contains(label))
            .expect("label should be visible");
        let line = lines[row];
        let byte_offset = line.find(label).unwrap();
        let column = line[..byte_offset].chars().count() as u16;
        let cell = &terminal.backend().buffer()[(column, row as u16)];
        assert_eq!(cell.fg, Color::Black, "label should use dark foreground");
        assert_eq!(cell.bg, Color::White, "label should have a light backdrop");
        assert!(cell.modifier.contains(Modifier::BOLD));
    }

    fn assert_gauge_track_uses_terminal_background(
        terminal: &Terminal<TestBackend>,
        display: &str,
        label: &str,
    ) {
        let row = display
            .lines()
            .position(|line| line.contains(label))
            .unwrap_or_else(|| panic!("gauge label should be visible: {display}"));
        let buffer = terminal.backend().buffer();
        let track = &buffer[(buffer.area.width.saturating_sub(3), row as u16)];
        assert_eq!(track.bg, Color::Reset, "unfilled track for {label}");
    }

    #[test]
    fn displays_metrics_tabs_and_hides_credentials() {
        let summary = json!({"totals":{"total_tokens":42,"request_count":3,"input_tokens":30,"output_tokens":12,"cache_read_input_tokens":4,"cache_creation_input_tokens":2,"total_nano_aiu":100,"costs":[{"currency":"USD","amount":0.01}]},"byModel":[{"model":"gpt-thing","request_count":3,"total_tokens":42}]});
        let daily = json!({"days":[{"totals":{"total_tokens":42}}]});
        let events = json!({"items":[{"model":"gpt-thing","endpoint":"responses","total_tokens":42,"request_outcome":"completed","created_at_ms":1795180800000i64}],"total_pages":2});
        let quota = json!({"windows":[{"name":"Premium","usedPercent":35.0}]});
        let mut terminal = Terminal::new(TestBackend::new(120, 30)).unwrap();
        let mut v = view(&summary, &daily, &events, &quota);
        for (tab, expected) in [
            (0, "42"),
            (1, "Premium"),
            (2, "gpt-thing"),
            (3, "responses"),
        ] {
            v.tab = tab;
            terminal.draw(|f| render(f, &v)).unwrap();
            let text = render_text(&terminal);
            assert!(text.contains(expected), "missing {expected}: {text}");
            assert!(!text.contains("password"));
            assert!(!text.contains("api_key"));
        }
    }

    #[test]
    fn small_terminal_missing_data_and_control_chars_are_safe() {
        assert_eq!(clean("bad\u{1b}[31m\nvalue"), "bad [31m value");
        let mut terminal = Terminal::new(TestBackend::new(20, 5)).unwrap();
        let null = Value::Null;
        let mut v = view(&null, &null, &null, &null);
        v.summary = None;
        v.quota = None;
        v.events = None;
        v.daily = None;
        v.error = Some("bad\u{1b}[31m");
        for tab in 0..4 {
            v.tab = tab;
            terminal.draw(|f| render(f, &v)).unwrap();
        }
        assert!(render_text(&terminal).contains("Terminal too small"));
        let mut terminal = Terminal::new(TestBackend::new(55, 14)).unwrap();
        for tab in 0..4 {
            v.tab = tab;
            terminal.draw(|f| render(f, &v)).unwrap();
        }
        assert!(!render_text(&terminal).contains('\u{1b}'));
    }

    #[test]
    fn model_offset_scrolls_and_clamps() {
        let summary = json!({"byModel":[{"model":"first"},{"model":"second"},{"model":"third"}]});
        let null = Value::Null;
        let mut v = view(&summary, &null, &null, &null);
        v.tab = 2;
        v.model_offset = 1;
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("second"));
        assert!(!display.contains("first"));
        v.model_offset = usize::MAX;
        terminal.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&terminal).contains("third"));
    }

    #[test]
    fn model_breakdown_includes_cache_write_total_and_timing_without_clipping() {
        let null = Value::Null;
        let summary = json!({"byModel":[{"model":"example","request_count":11,"input_tokens":101,"output_tokens":202,"cache_read_input_tokens":303,"cache_creation_input_tokens":404,"total_tokens":1010,"average_first_token_ms":12.5,"output_tokens_per_second":8.75,"costs":[]} ]});
        let mut v = view(&summary, &null, &null, &null);
        v.tab = 2;
        for (width, height) in [(42, 24), (80, 24), (178, 46)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&terminal);
            for expected in [
                "example",
                "Requests",
                "Input",
                "Output",
                "Cache read",
                "Cache write",
                "Total",
                "Avg TTFT ms",
                "Output tok/s",
                "101",
                "202",
                "303",
                "404",
                "1,010",
                "12.50",
                "8.75",
            ] {
                assert!(
                    display.contains(expected),
                    "missing {expected} at {width}x{height}: {display}"
                );
            }
        }
    }

    #[test]
    fn model_breakdown_handles_large_numbers_and_missing_metrics() {
        let null = Value::Null;
        let summary = json!({"byModel":[{"model":"example","input_tokens":i64::MAX,"output_tokens":null,"cache_read_input_tokens":0,"cache_creation_input_tokens":7,"total_tokens":7}]});
        let mut v = view(&summary, &null, &null, &null);
        v.tab = 2;
        let mut terminal = Terminal::new(TestBackend::new(42, 24)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("9,223,372,036,854,775,807"), "{display}");
        assert!(display.contains("Output: —"), "{display}");
        assert!(display.contains("Avg TTFT ms: —"), "{display}");
        assert!(display.contains("Output tok/s: —"), "{display}");
        let mut short = Terminal::new(TestBackend::new(42, 12)).unwrap();
        short.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&short).contains("Resize taller"));
    }

    #[test]
    fn model_prices_and_spend_are_distinct_and_exactly_joined() {
        let null = Value::Null;
        let summary = json!({"byModel":[
            {"model":"model-a","total_nano_aiu":1,"costs":[{"currency":"USD","amount":0.01}]},
            {"model":"model-b","total_nano_aiu":null,"costs":[]}
        ]});
        let catalog = vec![CatalogModel {
            id: "model-a".into(),
            default_prices: Some(PriceTier {
                verified: Some(VerifiedQuote {
                    input: Some(2.0),
                    output: Some(10.0),
                    cache_read: Some(0.5),
                    cache_write: Some(3.0),
                    source: "GitHub reference 2026-11-20; promo applies".into(),
                }),
                ..Default::default()
            }),
            ..Default::default()
        }];
        let mut v = view(&summary, &null, &null, &null);
        v.tab = 2;
        v.catalog = Some(&catalog);
        for (width, height) in [(178, 46), (80, 24), (42, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&terminal);
            for value in [
                "model-a",
                "cr/1M",
                "AIU (partial?)",
                "0.000000001",
                "USD 0.0100",
            ] {
                assert!(
                    display.contains(value),
                    "missing {value} at {width}x{height}: {display}"
                );
            }
            v.show_model_detail = true;
            let mut seen = String::new();
            let count = catalog_ui::usage_detail_line_count(
                &summary["byModel"][0],
                Some(&catalog),
                width,
                v.exact_counts,
            );
            for scroll in 0..count {
                v.model_detail_scroll = scroll as u16;
                terminal.draw(|f| render(f, &v)).unwrap();
                seen.push_str(&render_text(&terminal));
            }
            for value in [
                "0.000000001",
                "reference credits",
                "output 10",
                "cache read 0.5",
                "GitHub reference",
            ] {
                assert!(
                    seen.contains(value),
                    "missing {value} at {width}x{height}: {seen}"
                );
            }
            v.show_model_detail = false;
            v.model_detail_scroll = 0;
        }
        assert_eq!(
            catalog_ui::reference_output(Some(&catalog), &summary["byModel"][1]),
            "—"
        );
        assert_eq!(
            catalog_ui::reference_output(None, &summary["byModel"][0]),
            "—"
        );
        let duplicate = vec![catalog[0].clone(), catalog[0].clone()];
        assert_eq!(
            catalog_ui::reference_output(Some(&duplicate), &summary["byModel"][0]),
            "—"
        );
    }

    #[test]
    fn sixth_tab_displays_catalog_and_its_controls() {
        let null = Value::Null;
        let catalog = [CatalogModel {
            id: "available-model".into(),
            ..Default::default()
        }];
        let mut v = view(&null, &null, &null, &null);
        v.tab = 5;
        v.catalog = Some(&catalog);
        for (width, height) in [(178, 46), (80, 24), (42, 24)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&terminal);
            for expected in ["available-model", "s sort", "o order"] {
                assert!(display.contains(expected), "{width}x{height}: {display}");
            }
        }
    }

    #[test]
    fn event_offset_scrolls_and_clamps_within_page() {
        let null = Value::Null;
        let events = json!({"items":[{"model":"first"},{"model":"second"},{"model":"third"}],"total_pages":2});
        let mut v = view(&null, &null, &events, &null);
        v.tab = 3;
        v.page = 2;
        v.event_offset = 1;
        let mut terminal = Terminal::new(TestBackend::new(100, 18)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("second"));
        assert!(!display.contains("first"));
        assert!(display.contains("page 2 / 2"));
        v.event_offset = usize::MAX;
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("third"));
        assert!(display.contains("3–3 / 3"));
    }

    #[test]
    fn request_counts_are_separate_and_visible_in_wide_and_narrow_terminals() {
        let null = Value::Null;
        let events = json!({"items":[{"model":"example","endpoint":"responses","request_outcome":"completed","input_tokens":101,"output_tokens":202,"cache_read_input_tokens":303,"cache_creation_input_tokens":404,"total_tokens":1010}],"total_pages":1});
        let mut v = view(&null, &null, &events, &null);
        v.tab = 3;
        for (width, height) in [(42, 24), (80, 24), (120, 24), (160, 24), (178, 46)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&terminal);
            for expected in [
                "Input",
                "Output",
                "Cache read",
                "Cache write",
                "Total",
                "101",
                "202",
                "303",
                "404",
                "1,010",
            ] {
                assert!(
                    display.contains(expected),
                    "missing {expected} at width {width}: {display}"
                );
            }
        }
    }

    #[test]
    fn large_and_missing_values_are_not_silently_truncated_or_invented() {
        let null = Value::Null;
        let events = json!({"items":[{"model":"example","input_tokens":i64::MAX,"output_tokens":null,"cache_read_input_tokens":3,"cache_creation_input_tokens":4,"total_tokens":10}],"total_pages":1});
        let mut v = view(&null, &null, &events, &null);
        v.tab = 3;
        let mut terminal = Terminal::new(TestBackend::new(42, 20)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("9,223,372,036,854,775,807"), "{display}");
        assert!(display.contains("Output: —"), "{display}");
        let mut short = Terminal::new(TestBackend::new(42, 12)).unwrap();
        short.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&short).contains("Resize to at least 42"));
    }

    #[test]
    fn request_detail_shows_reported_subcounts_without_adding_them() {
        let null = Value::Null;
        let events = json!({"items":[
            {"model":"first"},
            {"model":"second","input_tokens":100,"output_tokens":20,"cache_read_input_tokens":10,"cache_creation_input_tokens":4,"total_tokens":134,
             "token_details":{"output_tokens_details.reasoning_tokens":7,"input_tokens_details.audio_tokens":3,"bad":-1}}
        ],"total_pages":1});
        let mut v = view(&null, &null, &events, &null);
        v.tab = 3;
        v.event_offset = 1;
        v.show_event_detail = true;
        let mut terminal = Terminal::new(TestBackend::new(178, 46)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        for expected in [
            "Model: second",
            "Input: 100",
            "Output: 20",
            "Cache read: 10",
            "Cache write: 4",
            "Total: 134",
            "Provider-reported subcounts",
            "Overlapping; do not sum",
            "output_tokens_details.reasoning_tokens",
            "input_tokens_details.audio_tokens",
        ] {
            assert!(display.contains(expected), "missing {expected}: {display}");
        }
        assert!(!display.contains("bad"));
        assert!(!display.contains("Model: first"));
    }

    #[test]
    fn request_detail_historic_missing_and_scroll_bounds_are_explicit() {
        let null = Value::Null;
        let historic = json!({"model":"old","input_tokens":null});
        let events = json!({"items":[historic.clone()],"total_pages":1});
        let mut v = view(&null, &null, &events, &null);
        v.tab = 3;
        v.show_event_detail = true;
        let mut terminal = Terminal::new(TestBackend::new(80, 24)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("Input: —"), "{display}");
        assert!(
            display.contains("Not reported (including older rows)"),
            "{display}"
        );
        v.detail_scroll = usize::MAX;
        terminal.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&terminal).contains("Not reported (including older rows)"));
        assert_eq!(event_detail_line_count(&historic), 14);
    }

    #[test]
    fn short_request_errors_are_visible_and_long_errors_are_popup_lines() {
        let short = json!({
            "request_outcome":"error",
            "error_code":"invalid_request_body",
            "error_message":"Missing required field."
        });
        assert_eq!(event_error_lines(&short, 100).len(), 2);

        let long = json!({
            "request_outcome":"error",
            "error_code":"invalid_request_body",
            "error_message":format!("{} details", "very-long-error ".repeat(20))
        });
        assert!(event_error_lines(&long, 30).len() > 2);
        assert!(
            event_error_lines(&long, 30)
                .iter()
                .all(|line| line.chars().count() <= 30)
        );
    }

    #[test]
    fn detail_long_fields_and_values_are_bounded_on_small_terminals() {
        let event = json!({"token_details": {"an_extremely_long_provider_reported_token_field_name_that_must_be_wrapped":i64::MAX}});
        let lines = event_detail_lines(&event, true);
        assert!(
            lines
                .iter()
                .any(|line| line.contains("9,223,372,036,854,775,807"))
        );
        assert!(lines.iter().all(|line| line.chars().count() <= 38));
        let unsafe_event = json!({"token_details":{"path\u{1b}[31m":2}});
        assert!(
            event_detail_lines(&unsafe_event, true)
                .iter()
                .all(|line| !line.contains('\u{1b}'))
        );
    }

    #[test]
    fn selected_request_is_marked_and_incomplete_is_yellow() {
        let null = Value::Null;
        let events = json!({"items":[{"model":"first"},{"model":"selected","request_outcome":"incomplete","total_tokens":3}],"total_pages":1});
        let mut v = view(&null, &null, &events, &null);
        v.tab = 3;
        v.event_offset = 1;
        let mut terminal = Terminal::new(TestBackend::new(178, 46)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("> selected"), "{display}");
        let (y, line) = display
            .lines()
            .enumerate()
            .find(|(_, line)| line.contains("incomplete"))
            .unwrap();
        let index = line.find("incomplete").unwrap();
        let x = line[..index].chars().count();
        let cell = &terminal.backend().buffer()[(x as u16, y as u16)];
        assert_eq!(cell.fg, Color::Yellow);
        assert_eq!(cell.bg, Color::DarkGray);
    }

    #[test]
    fn rolling_overview_displays_reported_counts_and_does_not_invent_missing_windows() {
        let null = Value::Null;
        let rates = json!({"windows":[
            {"id":"minute","duration_seconds":60,"totals":{"request_count":11,"total_tokens":111,"costs":[]}},
            {"id":"hour","duration_seconds":3600,"totals":{"request_count":22,"total_tokens":222,"costs":[]}}
        ]});
        let mut v = view(&null, &null, &null, &null);
        v.rates = Some(&rates);
        for (width, height) in [(42, 24), (178, 46)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&terminal);
            assert!(display.contains("Rolling reported counts"), "{display}");
            for header in RATE_TABLE_HEADERS {
                assert!(display.contains(header), "missing {header}: {display}");
            }
            let rows = rate_table_rows(Some(&rates), false).unwrap();
            assert_eq!(
                rows[0],
                ["All".to_owned(), "—".into(), "—".into(), "—".into()]
            );
            assert_eq!(
                rows[1],
                ["1m".to_owned(), "11".into(), "111".into(), "—".into()]
            );
            assert_eq!(
                rows[2],
                ["1h".to_owned(), "22".into(), "222".into(), "—".into()]
            );
            assert_eq!(
                rows[3],
                ["24h".to_owned(), "—".into(), "—".into(), "—".into()]
            );
            assert_eq!(
                rows[4],
                ["7d".to_owned(), "—".into(), "—".into(), "—".into()]
            );
            assert_eq!(
                rows[5],
                ["30d".to_owned(), "—".into(), "—".into(), "—".into()]
            );
        }
    }

    #[test]
    fn rolling_week_and_month_are_visible_globally_and_per_session() {
        let null = Value::Null;
        let windows = json!([
            {"id":"minute","duration_seconds":60,"totals":{"request_count":1,"total_tokens":10,"costs":[{"currency":"USD","amount":0.01}]}},
            {"id":"hour","duration_seconds":3600,"totals":{"request_count":2,"total_tokens":20,"costs":[{"currency":"USD","amount":0.02}]}},
            {"id":"day","duration_seconds":86400,"totals":{"request_count":3,"total_tokens":30,"costs":[{"currency":"USD","amount":0.03}]}},
            {"id":"week","duration_seconds":604800,"totals":{"request_count":4,"total_tokens":40,"costs":[{"currency":"USD","amount":0.04}]}},
            {"id":"month","duration_seconds":2592000,"totals":{"request_count":5,"total_tokens":50,"costs":[{"currency":"USD","amount":0.05}]}}
        ]);
        let rates = json!({"windows": windows});
        let session_rates = json!({"session_id":"selected","windows":rates["windows"]});
        let sessions_data = json!({"items":[{"session_id":"selected","request_count":5,"input_tokens":20,"output_tokens":30,"cache_read_input_tokens":0,"cache_creation_input_tokens":0,"total_tokens":50,"costs":[]}],"total_pages":1});
        let mut v = view(&null, &null, &null, &null);
        v.rates = Some(&rates);
        v.sessions = Some(&sessions_data);
        v.session_rates = Some(&session_rates);
        for (width, height) in [(178, 46), (80, 24), (42, 24)] {
            for tab in [0, 4] {
                v.tab = tab;
                let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
                terminal.draw(|f| render(f, &v)).unwrap();
                let display = render_text(&terminal);
                if tab == 0 {
                    for header in RATE_TABLE_HEADERS {
                        assert!(display.contains(header), "missing {header}: {display}");
                    }
                    let rows = rate_table_rows(Some(&rates), false).unwrap();
                    for (index, expected) in [
                        ["All", "—", "—", "—"],
                        ["1m", "1", "10", "USD 0.0100"],
                        ["1h", "2", "20", "USD 0.0200"],
                        ["24h", "3", "30", "USD 0.0300"],
                        ["7d", "4", "40", "USD 0.0400"],
                        ["30d", "5", "50", "USD 0.0500"],
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        for column in 0..4 {
                            assert_eq!(
                                rows[index][column], expected[column],
                                "wrong table row {index}, column {column}"
                            );
                        }
                    }
                } else {
                    for expected in [
                        "1m: 1 req / 10 tok",
                        "1h: 2 req / 20 tok",
                        "24h: 3 req / 30 tok",
                        "7d: 4 req / 40 tok",
                        "30d: 5 req / 50 tok",
                        "USD 0.0400",
                        "USD 0.0500",
                    ] {
                        assert!(
                            display.contains(expected),
                            "missing {expected} in tab {tab} at {width}x{height}: {display}"
                        );
                    }
                }
            }
        }
        // Very small screens must explicitly request a resize rather than truncate.
        for tab in [0, 4] {
            v.tab = tab;
            let mut terminal = Terminal::new(TestBackend::new(42, 12)).unwrap();
            terminal.draw(|f| render(f, &v)).unwrap();
            assert!(render_text(&terminal).contains("Resize"));
        }
    }

    #[test]
    fn rolling_week_and_month_respect_count_units_and_missing_values() {
        let rates = json!({"windows":[
            {"id":"week","duration_seconds":604800,"totals":{"request_count":1200,"total_tokens":1234567}},
            {"id":"month","duration_seconds":2592000,"totals":{"request_count":null}}
        ]});
        let compact = rate_lines(Some(&rates), 100, false).join("\n");
        assert!(compact.contains("7d: 1.2K req / ~1.23M tok"), "{compact}");
        assert!(compact.contains("30d: — req / — tok"), "{compact}");
        let exact = rate_lines(Some(&rates), 100, true).join("\n");
        assert!(exact.contains("7d: 1,200 req / 1,234,567 tok"), "{exact}");
        assert!(exact.contains("30d: — req / — tok"), "{exact}");
    }

    #[test]
    fn sessions_display_breakdowns_and_only_the_selected_sessions_rates() {
        let null = Value::Null;
        let sessions_data = json!({"items":[
            {"session_id":"first","request_count":1,"input_tokens":10,"output_tokens":20,"cache_read_input_tokens":30,"cache_creation_input_tokens":40,"total_tokens":100,"costs":[]},
            {"session_id":"selected","request_count":2,"input_tokens":101,"output_tokens":202,"cache_read_input_tokens":303,"cache_creation_input_tokens":404,"total_tokens":1010,"costs":[]}
        ],"total_pages":2});
        let rates = json!({"session_id":"selected","windows":[
            {"id":"minute","duration_seconds":60,"totals":{"request_count":12,"total_tokens":120,"costs":[]}},
            {"id":"hour","duration_seconds":3600,"totals":{"request_count":23,"total_tokens":230,"costs":[]}},
            {"id":"day","duration_seconds":86400,"totals":{"request_count":34,"total_tokens":340,"costs":[]}}
        ]});
        let mut v = view(&null, &null, &null, &null);
        v.tab = 4;
        v.session_page = 2;
        v.session_offset = 1;
        v.sessions = Some(&sessions_data);
        v.session_rates = Some(&rates);
        for (width, height) in [(42, 30), (100, 30), (178, 46)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&terminal);
            for expected in [
                "Sessions",
                "page 2 / 2",
                "selected",
                "101",
                "202",
                "303",
                "404",
                "1,010",
                "12 req / 120 tok",
                "23 req / 230 tok",
                "34 req / 340 tok",
            ] {
                assert!(
                    display.contains(expected),
                    "missing {expected} at {width}x{height}: {display}"
                );
            }
        }
        let stale = json!({"session_id":"first","windows":[{"id":"minute","duration_seconds":60,"totals":{"request_count":9999,"total_tokens":9999}}]});
        v.session_rates = Some(&stale);
        let mut terminal = Terminal::new(TestBackend::new(178, 46)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("Session rates: unavailable"), "{display}");
        assert!(!display.contains("9,999"));
    }

    #[test]
    fn quota_counts_show_reported_values_without_inventing_units_or_remaining() {
        let null = Value::Null;
        let quota = json!({"tokenBasedBilling":true,"windows":[
            {"name":"Premium","unit":"requests","used":400.0,"limit":1000.0,"remaining":600.0,"reportedQuotaRemaining":600.25,"usedPercent":40.0,"resetDate":"2026-12-01"},
            {"name":"Chat","unit":"requests","unlimited":true},
            {"name":"Completions","unit":"requests","used":11.0,"limit":40.0,"usedPercent":27.5}
        ]});
        let mut v = view(&null, &null, &null, &quota);
        v.tab = 1;
        for (width, height) in [(42, 24), (80, 24), (178, 46)] {
            let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
            terminal.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&terminal);
            for expected in [
                "Token-based billing; unit unconfirmed",
                "── Premium · units · reset:",
                "Used (derived): 400 / Limit: 1,000",
                "Remaining: 600.25",
                "reset: 2026-12-01",
                "40.0% used",
                "── Chat · units · reset:",
                "Limit: Unlimited",
                "── Completions · units · reset:",
                "Used (derived): 11 / Limit: 40",
                "Remaining: —",
            ] {
                assert!(
                    display.contains(expected),
                    "missing {expected} at {width}x{height}: {display}"
                );
            }
            if width == 178 {
                assert!(
                    display.contains("┌ Usage"),
                    "missing boxed gauge: {display}"
                );
            }
            assert!(
                !display.contains("quota_remaining:"),
                "duplicate balance: {display}"
            );
            assert!(
                !display.contains("requests"),
                "unsupported unit claim: {display}"
            );
            assert!(
                !display.contains("Remaining: 29"),
                "inferred remaining: {display}"
            );
        }
    }

    #[test]
    fn quota_shows_runout_eta_in_the_boxed_usage_gauge() {
        let null = Value::Null;
        let now_seconds = Utc::now().timestamp();
        let reset_at = now_seconds + 4 * 24 * 60 * 60;
        let quota = json!({"windows":[{
            "name":"Premium",
            "usedPercent":41.6,
            "remaining":100,
            "resetAt": reset_at,
            "runoutEstimate":"~2d 3h",
            "runoutEstimateSampleSpanMs": 6 * 24 * 60 * 60 * 1000 + 2 * 60 * 60 * 1000,
            "runoutEstimateSampleCount": 84
        }]});
        let mut v = view(&null, &null, &null, &quota);
        v.tab = 1;
        let mut terminal = Terminal::new(TestBackend::new(100, 30)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(
            display.contains("Remaining: 100 · ETA: ~2d 3h · based on 6d 2h (84 samples)"),
            "{display}"
        );
        assert!(display.contains("┌ Usage"), "{display}");
        assert!(display.contains("41.6% used"), "{display}");
        assert_high_contrast_label(&terminal, &display, "41.6% used");
        assert_gauge_track_uses_terminal_background(&terminal, &display, "41.6% used");
        assert!(
            display.contains("Forecast vs refresh: Projected to run out before quota refresh")
                || display.contains("before quota refresh"),
            "{display}"
        );
        let gauge_line = display
            .lines()
            .find(|line| line.contains("41.6% used"))
            .expect("usage gauge label should be rendered");
        assert!(
            !gauge_line.contains("refresh"),
            "forecast status should not be in the gauge: {gauge_line}"
        );
        let display_lines: Vec<_> = display.lines().collect();
        let usage_bottom = display_lines
            .iter()
            .position(|line| line.contains("│└") && line.contains("┘│"))
            .unwrap_or_else(|| panic!("usage bar should be boxed: {display}"));
        let period_top = display_lines
            .iter()
            .position(|line| line.contains("┌ Quota period · elapsed → projected depletion"))
            .expect("period progress bar should be boxed");
        assert_eq!(period_top, usage_bottom + 1, "{display}");
        let progress = quota_period_progress(reset_at, now_seconds).unwrap();
        let period_label = format!(
            "~{}/{}d elapsed",
            progress.elapsed_days, progress.total_days
        );
        let period_label_row = display_lines
            .iter()
            .position(|line| line.contains(&period_label))
            .expect("period progress label should be rendered");
        assert_eq!(period_label_row, period_top + 1, "{display}");
        assert_high_contrast_label(&terminal, &display, &period_label);
        assert_gauge_track_uses_terminal_background(&terminal, &display, &period_label);
    }

    #[test]
    fn quota_period_label_shows_elapsed_days_only() {
        let reset_at = Utc
            .with_ymd_and_hms(2026, 12, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let now = Utc
            .with_ymd_and_hms(2026, 12, 10, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let progress = quota_period_progress(reset_at, now).unwrap();
        assert_eq!(quota_period_label(progress), "~25/30d elapsed");
    }

    #[test]
    fn quota_runout_ratio_only_marks_depletion_before_refresh() {
        let reset_at = Utc
            .with_ymd_and_hms(2026, 12, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let now = Utc
            .with_ymd_and_hms(2026, 12, 10, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let ratio = quota_runout_period_ratio(reset_at, "~2d 3h", now).unwrap();
        // The runout point falls 2d 3h after a 25-day elapsed point in a 30-day period.
        assert!((ratio - (27.125 / 30.0)).abs() < 0.001);
        assert_eq!(quota_runout_period_ratio(reset_at, "~7d 0h", now), None);
    }

    #[test]
    fn quota_period_progress_shows_elapsed_days_of_estimated_monthly_cycle() {
        let reset_at = Utc
            .with_ymd_and_hms(2026, 12, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();
        let start = Utc
            .with_ymd_and_hms(2026, 11, 15, 0, 0, 0)
            .single()
            .unwrap()
            .timestamp();

        let halfway = quota_period_progress(reset_at, start + 15 * 24 * 60 * 60).unwrap();
        assert_eq!(halfway.total_days, 30);
        assert_eq!(halfway.elapsed_days, 15);
        assert!((halfway.ratio - 0.5).abs() < f64::EPSILON);

        let before_start = quota_period_progress(reset_at, start - 60).unwrap();
        assert_eq!(before_start.elapsed_days, 0);
        assert_eq!(before_start.ratio, 0.0);

        let after_reset = quota_period_progress(reset_at, reset_at + 60).unwrap();
        assert_eq!(after_reset.elapsed_days, 30);
        assert_eq!(after_reset.ratio, 1.0);
    }

    #[test]
    fn quota_refresh_forecast_compares_runout_with_refresh() {
        let now = 1_800_000_000;
        let before = json!({"resetAt": now + 4 * 24 * 60 * 60});
        let forecast = quota_refresh_forecast(&before, "~2d 3h", now);
        assert!(
            forecast
                .detail
                .contains("Projected to run out before quota refresh")
        );
        assert!(forecast.compact.contains("before refresh"));

        let after = json!({"resetAt": now + 24 * 60 * 60});
        let forecast = quota_refresh_forecast(&after, "~2d 3h", now);
        assert!(
            forecast
                .detail
                .contains("No runout is projected before refresh")
        );
        assert_eq!(forecast.compact, "after refresh (ETA ~2d 3h)");
    }

    #[test]
    fn quota_refresh_forecast_explains_uncertain_and_special_states() {
        let now = 1_800_000_000;
        let window = json!({"resetAt": now + 24 * 60 * 60});
        for (estimate, detail, compact) in [
            (
                "collecting samples",
                "collecting usage samples",
                "collecting samples",
            ),
            ("no drawdown", "no recent drawdown", "no drawdown"),
            ("unavailable", "ETA unavailable", "ETA unavailable"),
            (
                "<1m",
                "Projected to run out within 1 minute",
                "runs out <1m",
            ),
            ("already depleted", "already depleted", "already depleted"),
        ] {
            let forecast = quota_refresh_forecast(&window, estimate, now);
            assert!(
                forecast.detail.contains(detail),
                "{estimate}: {}",
                forecast.detail
            );
            assert_eq!(forecast.compact, compact, "{estimate}");
        }

        let unlimited =
            quota_refresh_forecast(&json!({"unlimited": true}), "collecting samples", now);
        assert_eq!(unlimited.compact, "unlimited");

        let due = quota_refresh_forecast(&json!({"resetAt": now}), "~1h", now);
        assert_eq!(due.compact, "refresh due");

        let missing_reset = quota_refresh_forecast(&json!({}), "~1h", now);
        assert_eq!(missing_reset.compact, "reset unknown");
    }

    #[test]
    fn runout_eta_parser_supports_reported_units() {
        assert_eq!(parse_runout_eta_seconds("~12m"), Some(12 * 60));
        assert_eq!(
            parse_runout_eta_seconds("~2h 5m"),
            Some(2 * 60 * 60 + 5 * 60)
        );
        assert_eq!(
            parse_runout_eta_seconds("~2d 3h"),
            Some(2 * 24 * 60 * 60 + 3 * 60 * 60)
        );
        for invalid in ["12m", "~0m", "~nope", "~2w", "~1h -2m", ""] {
            assert_eq!(parse_runout_eta_seconds(invalid), None, "{invalid}");
        }
    }

    #[test]
    fn quota_preserves_other_reported_units_and_explicit_missing_values() {
        let null = Value::Null;
        let quota = json!({"windows":[{"name":"Premium","unit":"credits","remaining":12.5,"usedPercent":10.0}]});
        let mut v = view(&null, &null, &null, &quota);
        v.tab = 1;
        let mut terminal = Terminal::new(TestBackend::new(178, 46)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        for expected in [
            "Premium",
            "Premium · credits · reset: —",
            "Used (derived): — / Limit: —",
            "Remaining: 12.5",
            "reset: —",
            "10.0% used",
        ] {
            assert!(display.contains(expected), "missing {expected}: {display}");
        }
        assert_eq!(quota_quantity(Some(&json!(-0.25))), "-0.25");
        assert_eq!(quota_quantity(Some(&json!(600.25))), "600.25");
    }

    #[test]
    fn quota_shows_previous_period_credits_and_percentages() {
        let null = Value::Null;
        let reset_at = Utc::now().timestamp() + 20 * 24 * 60 * 60;
        let quota = json!({"windows":[{
            "name":"Premium",
            "unit":"credits",
            "usedPercent":5.0,
            "used":10000,
            "limit":200000,
            "remaining":190000,
            "resetAt":reset_at,
            "previousPeriods":[{
                "resetAt":reset_at - 30 * 24 * 60 * 60,
                "used":180000,
                "limit":200000,
                "usedPercent":90.0
            }]
        }]});
        let mut v = view(&null, &null, &null, &quota);
        v.tab = 1;
        let mut terminal = Terminal::new(TestBackend::new(178, 46)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(
            display.contains("Previous periods (newest first):"),
            "{display}"
        );
        assert!(
            display.contains("180,000 / 200,000 used · 90.0% of quota"),
            "{display}"
        );
    }

    #[test]
    fn billing_action_requires_an_explicit_confirmation_prompt() {
        let null = Value::Null;
        let mut v = view(&null, &null, &null, &null);
        v.tab = 1;
        let mut wide = Terminal::new(TestBackend::new(178, 46)).unwrap();
        wide.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&wide).contains("b billing settings"));
        assert!(!render_text(&wide).contains("y open / n cancel"));
        v.confirm_billing = true;
        wide.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&wide);
        for expected in [
            "Open GitHub Copilot billing settings?",
            "y open / n cancel",
            "Selection changes are made by you in GitHub;",
            "this gateway does not switch",
            "automatically.",
            "https://github.com/settings/copilot/features",
        ] {
            assert!(display.contains(expected), "missing {expected}: {display}");
        }
        for height in [10, 12] {
            let mut narrow = Terminal::new(TestBackend::new(42, height)).unwrap();
            narrow.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&narrow);
            assert!(display.contains("y open / n cancel"), "{display}");
            assert!(
                display.contains("Selection changes are made by you"),
                "{display}"
            );
            assert!(
                display.contains("this gateway does not switch"),
                "{display}"
            );
            assert!(display.contains("automatically."), "{display}");
            assert!(
                display.contains("github.com/settings/copilot/feat"),
                "{display}"
            );
            assert!(display.contains("ures"), "{display}");
        }
    }

    #[test]
    fn count_units_are_exact_or_explicitly_approximate_without_float_precision_loss() {
        for (value, expected) in [
            (0i64, "0"),
            (999, "999"),
            (1000, "1K"),
            (1200, "1.2K"),
            (1230, "1.23K"),
            (1234, "~1.23K"),
            (999_995, "~1M"),
            (1_000_000, "1M"),
            (1_500_000, "1.5M"),
            (1_000_000_000, "1B"),
            (1_000_000_000_000, "1T"),
            (-1234, "~-1.23K"),
            (i64::MAX, "~9,223,372.04T"),
        ] {
            assert_eq!(count(Some(&json!(value)), false), expected, "{value}");
        }
        assert_eq!(
            count(Some(&json!(i64::MIN)), true),
            "-9,223,372,036,854,775,808"
        );
        assert_eq!(
            count(Some(&json!(u64::MAX)), true),
            "18,446,744,073,709,551,615"
        );
        assert_eq!(count(Some(&json!(u64::MAX)), false), "~18,446,744.07T");
        assert_eq!(count(None, false), "—");
        assert_eq!(count(Some(&json!(1.5)), false), "—");
        assert_eq!(quota_quantity(Some(&json!(144853.3))), "144,853.3");
    }

    #[test]
    fn count_toggle_reformats_all_usage_views_and_preserves_costs_and_quota() {
        let null = Value::Null;
        let totals = json!({"request_count":1200,"input_tokens":1234,"output_tokens":5678,"cache_read_input_tokens":1500,"cache_creation_input_tokens":4000,"total_tokens":11412,"total_nano_aiu":1234,"costs":[{"currency":"USD","amount":0.01}]});
        let summary = json!({"totals":totals,"byModel":[{"model":"example","request_count":1200,"input_tokens":1234,"output_tokens":5678,"cache_read_input_tokens":1500,"cache_creation_input_tokens":4000,"total_tokens":11412,"costs":[{"currency":"USD","amount":0.01}]}]});
        let events = json!({"items":[{"model":"example","input_tokens":1234,"output_tokens":5678,"cache_read_input_tokens":1500,"cache_creation_input_tokens":4000,"total_tokens":11412,"token_details":{"output_tokens_details.reasoning_tokens":1234}}],"total_pages":1});
        let sessions_data = json!({"items":[{"session_id":"session","request_count":1200,"input_tokens":1234,"output_tokens":5678,"cache_read_input_tokens":1500,"cache_creation_input_tokens":4000,"total_tokens":11412,"costs":[{"currency":"USD","amount":0.01}]}],"total_pages":1});
        let rates = json!({"windows":[{"id":"minute","duration_seconds":60,"totals":{"request_count":1200,"total_tokens":1234}},{"id":"hour","duration_seconds":3600,"totals":{}},{"id":"day","duration_seconds":86400,"totals":{}}]});
        let session_rates = json!({"session_id":"session","windows":rates["windows"]});
        let quota = json!({"tokenBasedBilling":true,"windows":[{"name":"Premium","remaining":144853.3,"reportedQuotaRemaining":144853.3}]});
        let mut v = view(&summary, &null, &events, &quota);
        v.sessions = Some(&sessions_data);
        v.rates = Some(&rates);
        v.session_rates = Some(&session_rates);
        let mut terminal = Terminal::new(TestBackend::new(178, 46)).unwrap();
        v.exact_counts = false;
        for tab in [0, 2, 3, 4] {
            v.tab = tab;
            terminal.draw(|f| render(f, &v)).unwrap();
            let display = render_text(&terminal);
            assert!(display.contains("~1.23K"), "tab {tab}: {display}");
            assert!(display.contains("u units"), "tab {tab}: {display}");
        }
        v.tab = 3;
        v.show_event_detail = true;
        terminal.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&terminal).contains("~1.23K"));
        v.exact_counts = true;
        terminal.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&terminal).contains("1,234"));
        v.tab = 0;
        v.show_event_detail = false;
        terminal.draw(|f| render(f, &v)).unwrap();
        let display = render_text(&terminal);
        assert!(display.contains("1,234"));
        assert!(display.contains("USD 0.0100"));
        v.exact_counts = false;
        v.tab = 1;
        terminal.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&terminal).contains("144,853.3"));
        let mut narrow = Terminal::new(TestBackend::new(42, 24)).unwrap();
        narrow.draw(|f| render(f, &v)).unwrap();
        assert!(render_text(&narrow).contains("u units"));
    }

    #[test]
    fn session_request_id_fallback_is_not_mislabeled_as_known_session() {
        let null = Value::Null;
        let sessions_data = json!({"items":[{"session_id":"request-id", "request_scoped_fallbacks":1}],"total_pages":1});
        let mut v = view(&null, &null, &null, &null);
        v.tab = 4;
        v.sessions = Some(&sessions_data);
        let mut terminal = Terminal::new(TestBackend::new(178, 46)).unwrap();
        terminal.draw(|f| render(f, &v)).unwrap();
        assert!(
            render_text(&terminal).contains("Request-ID fallback; client session not established")
        );
    }
}
