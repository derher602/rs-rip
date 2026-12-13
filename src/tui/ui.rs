//! Draws the app's state: a front page, with windows on top of it.

use std::collections::VecDeque;
use std::time::Instant;

use ratatui::Frame;
use ratatui::layout::{Alignment, Constraint, Flex, Layout, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Clear, Padding, Paragraph};
use ratatui_image::{Image, protocol::Protocol};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::app::{AtmosCheck, App, Choice, Owned, Part, Row, Stage, Window, list_lines};
use super::art;
use crate::download::{Format, Job, JobState, Progress, Song, SongResult};
use crate::explain::explain;
use crate::wrapper::Status;

/// How many lines of each log are kept.
pub const LOG_LINES: usize = 200;

const ACCENT: Color = Color::Cyan;
const SELECTED: Color = Color::Indexed(236);
const PROMPT: &str = "❯ ";
const PAGE_WIDTH: u16 = 96;
const SEARCH_WIDTH: u16 = 72;
const SIGN_IN_WIDTH: u16 = 64;
const SIGN_IN_HEIGHT: u16 = 12;
/// How many finished downloads the front page shows.
const RECENT: usize = 8;
const SEARCH_HEIGHT: u16 = 3;
const AGE_WIDTH: usize = 10;
/// "Lossless ✓  Atmos ✓"
const CHECKS_WIDTH: usize = 19;
/// Windows narrower than this inside don't show covers.
const COVER_MIN_WIDTH: u16 = 76;
/// Room for "✓ 12/12 L+A" in the results.
const MARK_WIDTH: usize = 12;

const LOGO: [&str; 4] = [
    "█▀▀▄ ▄▀▀▀      █▀▀▄ ▀ ▄▄▄  ",
    "█▀█   ▀▀▄ ▀▀▀▀ █▀█  █ █  █ ",
    "▀  ▀ ▀▀▀       ▀  ▀ ▀ █▀▀  ",
    "                      ▀    ",
];
const LOGO_WIDTH: u16 = 27;
const LOGO_HEIGHT: u16 = LOGO.len() as u16;

/// Below this, parts of the app are hidden.
const GOOD_SIZE: (u16, u16) = (60, 18);
/// Below this, nothing useful fits.
const LEAST_SIZE: (u16, u16) = (30, 8);

pub fn draw(frame: &mut Frame, app: &App, cover: Option<&Protocol>) {
    let area = frame.area();
    if area.width < LEAST_SIZE.0 || area.height < LEAST_SIZE.1 {
        let text = format!("Window too small ({}×{})", area.width, area.height);
        let lines = wrap_words(&text, area.width as usize);
        let height = (lines.len() as u16).min(area.height);
        let lines: Vec<Line> = lines.into_iter().map(|l| Line::from(l.yellow()).centered()).collect();
        frame.render_widget(Paragraph::new(lines), centered(area, area.width, height));
        return;
    }
    let [bar, page] = [Rect { height: area.height.min(1), ..area }, body(area)];
    draw_top_bar(frame, app, bar);
    let page = centered(page, PAGE_WIDTH, page.height);

    let width = page.width.saturating_sub(4) as usize;
    let lines = download_rows(app, width);
    let wanted = if lines.is_empty() { 0 } else { lines.len() as u16 + 2 };
    let available = page.height.saturating_sub(SEARCH_HEIGHT);
    // Whatever the downloads leave over, the search box and logo are centred in.
    let height = match wanted.min((page.height * 3 / 5).max(5)).min(available) {
        0..3 => 0,
        height => height,
    };
    let gap = u16::from(height > 0 && available > height);
    let [hero, _, downloads] =
        Layout::vertical([Constraint::Min(0), Constraint::Length(gap), Constraint::Length(height)])
            .areas(page);
    draw_hero(frame, app, hero);
    draw_downloads(frame, app, lines, downloads);

    for window in app.windows() {
        dim(frame);
        match window {
            Window::Results => draw_results(frame, app, cover),
            Window::Songs => draw_songs(frame, app, cover),
            Window::Details => draw_details(frame, app),
            Window::Settings => draw_settings(frame, app),
            Window::Confirm => draw_pasted(frame, app),
            Window::Downloads => draw_downloads_window(frame, app),
            Window::Logs => draw_logs(frame, app),
            Window::SignIn => draw_sign_in(frame, app),
            Window::Import => draw_import(frame, app),
            Window::Discography => draw_discography(frame, app),
        }
    }
    if app.confirm_quit {
        dim(frame);
        draw_confirm(frame);
    }
}

fn centered(area: Rect, width: u16, height: u16) -> Rect {
    let [area] = Layout::horizontal([Constraint::Max(width)]).flex(Flex::Center).areas(area);
    let [area] = Layout::vertical([Constraint::Max(height)]).flex(Flex::Center).areas(area);
    area
}

fn panel<'a>(title: impl Into<Line<'a>>, border: Color) -> Block<'a> {
    Block::bordered()
        .border_type(BorderType::Rounded)
        .border_style(Style::new().fg(border))
        .title(title)
        .padding(Padding::horizontal(1))
}

/// Everything below the top bar, with a line of space when there's room.
fn body(area: Rect) -> Rect {
    let top = if area.height >= 20 { 2 } else { 1 }.min(area.height);
    Rect { y: area.y + top, height: area.height - top, ..area }
}

/// Fade everything drawn so far, so that a window stands out.
fn dim(frame: &mut Frame) {
    let mut area = frame.area();
    // Not the top bar.
    area.y += area.height.min(1);
    area.height = area.height.saturating_sub(1);
    let style = Style::new().fg(Color::DarkGray).bg(Color::Reset).remove_modifier(Modifier::BOLD);
    frame.buffer_mut().set_style(area, style);
}

/// Most of the terminal, or all of it when it's small.
fn window_area(frame: &Frame) -> Rect {
    let page = body(frame.area());
    if page.width < 80 || page.height < 22 {
        return page;
    }
    centered(page, page.width * 92 / 100, page.height * 94 / 100)
}

/// Clear a space on top of the page and draw a window there. Returns the space inside.
fn window(frame: &mut Frame, area: Rect, block: Block) -> Rect {
    // Room around the contents, unless that would squeeze them.
    let block = if area.width >= 60 && area.height >= 14 {
        block.padding(Padding::new(2, 2, 1, 0))
    } else {
        block
    };
    let inner = block.inner(area);
    frame.render_widget(Clear, area);
    frame.render_widget(block, area);
    inner
}

fn format_tabs(app: &App) -> Line<'static> {
    let mut tabs: Vec<Span> = vec![" ".into()];
    for (choice, name) in Choice::ALL {
        tabs.push(if choice == app.choice {
            format!(" {name} ").fg(Color::Black).bg(ACCENT).bold()
        } else {
            format!(" {name} ").dark_gray()
        });
    }
    tabs.push(" ".into());
    Line::from(tabs).alignment(Alignment::Right)
}

/// The search box, with the logo above it when there's room.
fn draw_hero(frame: &mut Frame, app: &App, area: Rect) {
    let about_library = library_line(app);
    let stats_height = u16::from(about_library.is_some() && area.height > SEARCH_HEIGHT);
    let without_logo = SEARCH_HEIGHT + stats_height;
    let show_logo = area.height >= without_logo + 1 + LOGO_HEIGHT && area.width >= LOGO_WIDTH;
    let logo_height = if show_logo { LOGO_HEIGHT + 1 } else { 0 };
    let hero = centered(area, SEARCH_WIDTH, without_logo + logo_height);
    let [logo, search, stats] = Layout::vertical([
        Constraint::Length(logo_height),
        Constraint::Length(SEARCH_HEIGHT),
        Constraint::Length(stats_height),
    ])
    .areas(hero);
    if let Some(text) = about_library.filter(|_| stats_height > 0) {
        let text = shorten(&text, stats.width as usize);
        frame.render_widget(Line::from(text.dark_gray()).centered(), stats);
    }

    let mut block = panel(" Search or paste a link ".bold(), ACCENT).title(format_tabs(app));
    if !app.notice.is_empty() && app.window().is_none() {
        let room = search.width.saturating_sub(6) as usize;
        block = block.title_bottom(format!(" {} ", shorten(&app.notice, room)).yellow());
    }
    let inner = block.inner(search);
    frame.render_widget(block, search);
    draw_input(frame, app, inner);
    if show_logo {
        let lines: Vec<Line> = LOGO.iter().map(|line| line.fg(ACCENT).into()).collect();
        frame.render_widget(Paragraph::new(lines), centered(logo, LOGO_WIDTH, LOGO_HEIGHT));
    }
}

/// How large the library is, or how the first scan is going.
fn library_line(app: &App) -> Option<String> {
    let stats = app.library.stats;
    if stats.songs == 0 {
        return app.indexing.map(|found| format!("Indexing your library… {} songs", thousands(found)));
    }
    let plural = |n: usize, word: &str| format!("{} {word}{}", thousands(n), if n == 1 { "" } else { "s" });
    Some(format!(
        "Library  {} · {} · {} · {}",
        plural(stats.songs, "song"),
        plural(stats.albums, "album"),
        plural(stats.artists, "artist"),
        size(stats.bytes)
    ))
}

fn thousands(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn size(bytes: u64) -> String {
    let gb = bytes as f64 / 1e9;
    match gb {
        10.0.. => format!("{gb:.0} GB"),
        1.0.. => format!("{gb:.1} GB"),
        _ => format!("{:.0} MB", bytes as f64 / 1e6),
    }
}

fn draw_input(frame: &mut Frame, app: &App, area: Rect) {
    if area.is_empty() {
        return;
    }
    let room = (area.width as usize).saturating_sub(PROMPT.width() + 1);
    let before: String = app.input.chars().take(app.cursor).collect();
    // Drop characters from the left until the cursor fits.
    let mut skip = 0;
    let mut cursor = before.width();
    for c in before.chars() {
        if cursor <= room {
            break;
        }
        cursor -= c.width().unwrap_or(0);
        skip += 1;
    }
    let visible: String = app.input.chars().skip(skip).collect();
    let text = if app.input.is_empty() {
        "song, album, artist or Apple Music link".dark_gray()
    } else {
        fit(&visible, room + 1).into()
    };
    frame.render_widget(Line::from(vec![PROMPT.fg(ACCENT).bold(), text]), area);
    if app.window().is_none() && !app.confirm_quit {
        frame.set_cursor_position((area.x + (PROMPT.width() + cursor) as u16, area.y));
    }
}

/// "2 of 5 done", for what was added since the queue was last empty.
fn batch_count(app: &App) -> String {
    let (done, total) = app.batch;
    format!("{done} of {total} done ")
}

/// Queued downloads, then the most recent finished ones.
fn download_rows(app: &App, width: usize) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let rows = app.rows();
    for row in rows.iter().filter(|row| !row.jobs.is_empty()) {
        lines.push(download_row(row, app, width));
        // Until its first song, a job has nothing to show.
        let running = row.jobs.iter().filter(|job| job.state.is_running() && !job.progress.songs.is_empty());
        lines.extend(running.map(|job| progress_bar(job, row.jobs.len() > 1, width)));
    }
    for row in rows.iter().filter(|row| row.jobs.is_empty()).take(RECENT) {
        lines.push(download_row(row, app, width));
        lines.extend(reason_line(row, width));
    }
    lines
}

/// What went wrong with a finished download, if anything did.
fn reason_line(row: &Row, width: usize) -> Option<Line<'static>> {
    let record = row.records.iter().find(|r| r.state.is_problem())?;
    let reason = explain(record.format, &record.state, &record.failures);
    Some(shorten(&format!("    ↳ {reason}"), width).dark_gray().into())
}

/// One line of the downloads window, where running downloads show every song.
fn list_line(row: &Row, part: Part, app: &App, width: usize) -> Line<'static> {
    let job = |format: Format| row.jobs.iter().find(|job| job.format == format);
    let indented = |line: Line<'static>| {
        let mut spans = vec![Span::raw("    ")];
        spans.extend(line.spans);
        Line::from(spans)
    };
    let room = width.saturating_sub(4);
    let line = match part {
        Part::Download => Some(download_row(row, app, width)),
        Part::Reason => reason_line(row, width),
        Part::Heading(format) => job(format).map(|job| {
            let heading = details_heading(job);
            indented(shorten(&heading.content, room).fg(ACCENT).into())
        }),
        Part::Song(format, index) => job(format).and_then(|job| {
            let song = job.progress.songs.get(index)?;
            Some(match song.result {
                // Starts with its number, so it needs less space in front.
                None => progress_bar(job, false, width),
                Some(_) => indented(song_line(song, room)),
            })
        }),
        Part::Left(format) => job(format).map(|job| {
            let left = job.progress.total.saturating_sub(job.progress.songs.len());
            indented(shorten(&format!("· {left} more to go"), room).dark_gray().into())
        }),
    };
    line.unwrap_or_default()
}

/// The sign that stands for a result, explained by `LEGEND`.
fn mark(state: &JobState) -> Span<'static> {
    match state {
        JobState::Waiting => "·".dark_gray(),
        JobState::Running => "▶".fg(ACCENT),
        JobState::Done(_) => "✓".green(),
        JobState::Partial(_) => "!".yellow(),
        JobState::Unavailable(_) => "–".yellow(),
        JobState::Failed(_) => "✗".red(),
        JobState::Cancelled => "○".dark_gray(),
    }
}

const LEGEND: &str = "✓ saved   ! partly saved   – not available   ✗ failed   ○ cancelled";

/// A check per format, always taking up the same space.
fn checks(row: &Row) -> Vec<Span<'static>> {
    let mut spans: Vec<Span> = Vec::new();
    let first = if row.state(Format::Video).is_some() { Format::Video } else { Format::Lossless };
    for (format, width, gap) in [(first, 8, "  "), (Format::Atmos, 5, "")] {
        match row.state(format) {
            Some(state) => spans.extend([format!("{:<width$} ", format.label()).into(), mark(state)]),
            None => spans.push(" ".repeat(width + 2).into()),
        }
        spans.push(gap.into());
    }
    spans
}

fn download_row(row: &Row, app: &App, width: usize) -> Line<'static> {
    let (text, color) = match row.jobs.first() {
        Some(_) if !app.signed_in => ("sign in to start, Ctrl+S".to_string(), Color::Yellow),
        Some(job) if job.state.is_running() => {
            let is_starting = job.progress.songs.is_empty();
            (if is_starting { "starting" } else { "" }.to_string(), Color::Reset)
        }
        Some(job) if job.retry.is_some() => {
            let at = job.retry.as_ref().map(|(at, _)| *at).unwrap_or_else(Instant::now);
            let left = at.saturating_duration_since(Instant::now()).as_secs();
            let tries = format!("({} of {})", job.attempt, super::app::RETRIES);
            let text = if left > 0 { format!("retrying in {left} s {tries}") } else { format!("retrying {tries}") };
            (text, Color::Yellow)
        }
        Some(_) => match app.wrapper {
            Status::Ready => ("waiting".to_string(), Color::DarkGray),
            Status::Starting => ("waiting for the wrapper".to_string(), Color::DarkGray),
            Status::Failed(_) => ("wrapper is not running, Ctrl+R".to_string(), Color::Red),
        },
        None => finished_text(row),
    };
    let age = match row.records.first() {
        Some(record) if row.jobs.is_empty() && width >= 50 => record.age(),
        _ => String::new(),
    };
    let age_width = if age.is_empty() { 0 } else { AGE_WIDTH };
    let room = width.saturating_sub(CHECKS_WIDTH + 2 + age_width);
    // Without space for both, the title matters more.
    let text_width = if room >= 36 { room * 2 / 5 } else { 0 };
    let title_width = room.saturating_sub(if text_width > 0 { text_width + 2 } else { 0 });

    let mut spans = vec![fit(row.title, title_width).into(), "  ".into()];
    spans.extend(checks(row));
    if text_width > 0 {
        spans.extend(["  ".into(), fit(&text, text_width).fg(color)]);
    }
    spans.push(format!("{age:>age_width$}").dark_gray());
    Line::from(spans)
}

/// The least successful result says the most.
fn finished_text(row: &Row) -> (String, Color) {
    let rank = |state: &JobState| match state {
        JobState::Failed(_) => 0,
        JobState::Partial(_) => 1,
        JobState::Cancelled => 2,
        JobState::Unavailable(_) => 3,
        _ => 4,
    };
    let Some(record) = row.records.iter().min_by_key(|r| rank(&r.state)) else {
        return Default::default();
    };
    match &record.state {
        JobState::Done(text) => (text.clone(), Color::DarkGray),
        JobState::Cancelled => ("cancelled".to_string(), Color::DarkGray),
        JobState::Unavailable(_) if row.records.len() > 1 => {
            (format!("no {} version", record.format.label()), Color::DarkGray)
        }
        JobState::Unavailable(text) => (text.clone(), Color::DarkGray),
        // The reason has its own line.
        JobState::Partial(text) => (text.split(": ").next().unwrap_or_default().to_string(), Color::Yellow),
        JobState::Failed(text) => match text.split_once(" tracks: ") {
            Some((count, _)) => (format!("{count} tracks · Enter retries"), Color::Red),
            None => ("failed · Enter retries".to_string(), Color::Red),
        },
        JobState::Waiting | JobState::Running => Default::default(),
    }
}

/// How the song being downloaded is doing.
fn progress_bar(job: &Job, show_format: bool, width: usize) -> Line<'static> {
    let progress = &job.progress;
    let Some(song) = progress.current().or(progress.songs.last()) else { return Line::default() };
    let format = if show_format { format!("{:<9}", job.format.label()) } else { String::new() };
    let start = format!("  {format}{}/{} ", progress.songs.len(), progress.total);
    let percent = if song.result.is_some() { 100 } else { song.percent.unwrap_or(0) };
    let stats = stats(song, width.saturating_sub(start.width() + 6 + 24));
    let room = width.saturating_sub(start.width() + 6 + stats.width());
    let bar_width = room / 2;
    let name_width = room - bar_width;
    let filled = bar_width * percent as usize / 100;
    let line = vec![
        start.dark_gray(),
        fit(&song.name, name_width.saturating_sub(1)).into(),
        " ".repeat(name_width.min(1)).into(),
        "━".repeat(filled).fg(ACCENT),
        "━".repeat(bar_width - filled).fg(Color::DarkGray),
        format!(" {percent:>3}% ").bold(),
        stats.dark_gray(),
    ];
    Line::from(line)
}

/// Speed, size and quality, leaving out the last ones if they don't fit.
fn stats(song: &Song, width: usize) -> String {
    let mut out = String::new();
    // Padded, so that the bar doesn't change length all the time.
    for (text, least) in [(&song.speed, 8), (&song.size, 6), (&song.quality, 0)] {
        let next = if text.is_empty() { String::new() } else { format!(" {text:<least$}") };
        if out.width() + next.width() > width {
            break;
        }
        out.push_str(&next);
    }
    out
}

fn draw_downloads(frame: &mut Frame, app: &App, lines: Vec<Line>, area: Rect) {
    if area.height < 3 {
        return;
    }
    let left = app.queued().count();
    let mut title = vec![" Downloads ".bold()];
    if left > 0 {
        title.push(batch_count(app).fg(ACCENT));
    }
    let options: &[&str] = if left > 0 {
        &[" ↓ every song and all history ", " ↓ open "]
    } else {
        &[" ↓ all history ", " ↓ open "]
    };
    let mut block = panel(Line::from(title), Color::DarkGray);
    // Leave space for the title's corner and the frame.
    if let Some(keys) = options.iter().find(|keys| keys.width() + 2 <= area.width as usize) {
        block = block.title_bottom(Line::from(keys.dark_gray()).alignment(Alignment::Right));
    }
    frame.render_widget(Paragraph::new(lines).block(block), area);
}

/// Every song of one download.
fn draw_details(frame: &mut Frame, app: &App) {
    let jobs = app.detailed_jobs();
    let title = jobs.first().map_or("", |job| &job.title);
    let area = window_area(frame);
    let title = format!(" {} ", shorten(title, area.width.saturating_sub(6) as usize));
    let block = panel(title.bold(), ACCENT).title_bottom(" ↑↓ scroll   Esc close ".dark_gray());
    let inner = window(frame, area, block);
    let width = inner.width as usize;

    let mut lines: Vec<Line> = Vec::new();
    let mut focus = 0;
    let mut index = 0;
    for job in jobs {
        if !lines.is_empty() {
            lines.push(Line::default());
        }
        lines.push(details_heading(job).into());
        for song in &job.progress.songs {
            let is_selected = app.details_selected == Some(index);
            let line = song_line(song, width);
            // Follow what's happening until the highlight is moved.
            if is_selected || (app.details_selected.is_none() && job.state.is_running()) {
                focus = lines.len();
            }
            lines.push(if is_selected { line.bg(SELECTED) } else { line });
            index += 1;
        }
        let Progress { total, songs } = &job.progress;
        if job.state.is_pending() && *total > songs.len() {
            let left = total - songs.len();
            lines.push(format!("· {left} more to go").dark_gray().into());
        }
    }
    let room = inner.height as usize;
    let start = scroll(focus, lines.len(), room);
    frame.render_widget(Paragraph::new(lines.into_iter().skip(start).take(room).collect::<Vec<_>>()), inner);
}

fn details_heading(job: &Job) -> Span<'static> {
    let Progress { total, .. } = job.progress;
    let text = match &job.state {
        JobState::Waiting => "waiting".to_string(),
        JobState::Running if total == 0 => "starting".to_string(),
        JobState::Running if total == 1 && job.progress.finished() == 0 => "1 song".to_string(),
        JobState::Running => format!("{} of {total} finished", job.progress.finished()),
        JobState::Cancelled => "cancelled".to_string(),
        JobState::Done(text) | JobState::Partial(text) | JobState::Unavailable(text) | JobState::Failed(text) => {
            text.clone()
        }
    };
    format!("{}  {text}", job.format.label().to_uppercase()).fg(ACCENT).bold()
}

fn song_line(song: &Song, width: usize) -> Line<'static> {
    let (sign, text, color) = match &song.result {
        None => {
            let percent = song.percent.unwrap_or(0);
            let text = format!("{percent:>3}%{}", stats(song, (width / 2).saturating_sub(4)));
            ("▶".fg(ACCENT), text, Color::Reset)
        }
        Some(SongResult::Done) => {
            let text = [song.size.as_str(), &song.quality].join("  ");
            ("✓".green(), text.trim().to_string(), Color::DarkGray)
        }
        Some(SongResult::AlreadyExists) => ("✓".green(), "already downloaded".to_string(), Color::DarkGray),
        Some(SongResult::Unavailable) => ("–".yellow(), "not available".to_string(), Color::Yellow),
        Some(SongResult::Failed(reason)) => ("✗".red(), reason.clone(), Color::Red),
    };
    let text_width = width.saturating_sub(4) / 2;
    let name_width = width.saturating_sub(4 + text_width);
    Line::from(vec![
        sign,
        " ".into(),
        fit(&song.name, name_width).into(),
        "  ".into(),
        shorten(&text, text_width).fg(color),
    ])
}

/// "✓ L+A" for songs in the library, "✓ 12/12" or "◐ 3/12" for albums.
fn owned_mark(owned: Owned) -> (String, Color) {
    match owned {
        Owned::Song(have) if have.any() => (format!("✓ {}", have.letters()), Color::Green),
        Owned::Album(have, total) if have.most() >= total => {
            (format!("✓ {}/{total} {}", have.most(), have.formats().letters()), Color::Green)
        }
        Owned::Album(have, total) => (format!("◐ {}/{total}", have.most()), Color::Yellow),
        _ => (String::new(), Color::Reset),
    }
}

/// Take space for a cover from the right side of a window, if it's wide enough.
fn draw_cover(frame: &mut Frame, app: &App, cover: Option<&Protocol>, inner: Rect) -> Rect {
    if inner.width < COVER_MIN_WIDTH || inner.height < art::SIZE.height {
        return inner;
    }
    let [list, side] =
        Layout::horizontal([Constraint::Min(0), Constraint::Length(art::SIZE.width)]).spacing(2).areas(inner);
    if let Some(cover) = cover {
        let place = Rect { height: art::SIZE.height, ..side };
        frame.render_widget(Image::new(cover), place);
        // Under it, why it looks the way it does.
        if let Some(note) = app.cover_note {
            let below = Rect { y: side.y + art::SIZE.height + 1, height: side.height.saturating_sub(art::SIZE.height + 1), ..side };
            let lines = wrap_words(note, below.width as usize);
            if lines.len() <= below.height as usize {
                let lines: Vec<Line> = lines.into_iter().map(|l| l.dark_gray().into()).collect();
                frame.render_widget(Paragraph::new(lines), below);
            }
        }
    }
    list
}

fn draw_songs(frame: &mut Frame, app: &App, cover: Option<&Protocol>) {
    let Some(picker) = &app.picker else { return };
    let area = window_area(frame);
    let title_room = (area.width as usize).saturating_sub(34);
    let album_id = picker.album.album_id;
    let mut title = vec![
        format!(" {} ", shorten(&picker.album.name, title_room)).bold(),
        format!("{}/{} ", picker.ticked_count(), picker.songs.len()).fg(ACCENT),
    ];
    match (app.atmos.get(&album_id), app.album_atmos(album_id)) {
        (_, Some((0, _))) => title.push("no Atmos ".dark_gray()),
        (_, Some((with, all))) if with == all => title.push("Atmos ".cyan()),
        (_, Some((with, all))) => title.push(format!("Atmos {with} of {all} ").cyan()),
        (Some(AtmosCheck::Checking), _) => title.push("checking Atmos… ".dark_gray()),
        _ => {}
    }
    let title = Line::from(title);
    let keys = [" Space tick   a all or none   ←→ format   Enter download   Esc back ", " Space   a all   Enter   Esc "];
    let keys = keys.iter().find(|keys| keys.width() + 2 <= area.width as usize).unwrap_or(&"");
    let block = panel(title, ACCENT).title(format_tabs(app)).title_bottom(keys.dark_gray());
    let inner = window(frame, area, block);
    let mut inner = draw_cover(frame, app, cover, inner);

    if picker.loading {
        frame.render_widget(Paragraph::new("Loading songs...".yellow()).centered(), centered(inner, inner.width, 1));
        return;
    }
    if !picker.problem.is_empty() {
        let lines = wrap_words(&picker.problem, inner.width as usize);
        let height = (lines.len() as u16).min(inner.height);
        let note: Vec<Line> = lines.into_iter().map(|l| l.yellow().into()).collect();
        frame.render_widget(Paragraph::new(note), Rect { height, ..inner });
        let used = (height + 1).min(inner.height);
        inner = Rect { y: inner.y + used, height: inner.height - used, ..inner };
    }
    let width = inner.width as usize;
    let room = inner.height as usize;
    let start = scroll(picker.selected, picker.songs.len(), room);
    let lines: Vec<Line> = picker
        .songs
        .iter()
        .zip(&picker.ticked)
        .enumerate()
        .skip(start)
        .take(room)
        .map(|(i, (song, ticked))| {
            let have = picker.have.get(i).copied().unwrap_or_default();
            let owned = if have.any() { format!("✓ {}", have.letters()) } else { String::new() };
            let owned_width = if width >= 40 { 6 } else { 0 };
            let atmos_width = if width >= 50 { 7 } else { 0 };
            let atmos = if app.song_atmos(album_id, &song.name) == Some(true) { "Atmos" } else { "" };
            let line = Line::from(vec![
                if *ticked { "[✓] ".fg(ACCENT) } else { "[ ] ".dark_gray() },
                format!("{:>3}  ", song.number).dark_gray(),
                fit(&song.name, width.saturating_sub(17 + owned_width + atmos_width)).into(),
                fit(atmos, atmos_width).cyan(),
                fit(&owned, owned_width).green(),
                format!("{:>8}", song.length).dark_gray(),
            ]);
            if i == picker.selected { line.bg(SELECTED).bold() } else { line }
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_pasted(frame: &mut Frame, app: &App) {
    let Some(pasted) = app.pasted.front() else { return };
    let page = body(frame.area());
    let area = centered(page, SEARCH_WIDTH, 8);
    let keys = [" Enter download   Esc skip   a all   ←→ format ", " Enter   Esc skip   a all "];
    let keys = keys.iter().find(|keys| keys.width() + 2 <= area.width as usize).unwrap_or(&"");
    let mut block = panel(" Download this? ".bold(), ACCENT).title_bottom(keys.dark_gray());
    if pasted.link.kind != "music-video" {
        block = block.title(format_tabs(app));
    }
    let inner = window(frame, area, block);
    let name = pasted.title.clone().unwrap_or_else(|| format!("{} (looking up its name)", pasted.link.id));
    let is_track = pasted.link.url.contains("?i=");
    let kind = match pasted.link.kind {
        _ if is_track => "Song",
        "song" => "Song",
        "album" => "Whole album",
        "playlist" => "Whole playlist",
        "station" => "Station",
        _ => "Music video",
    };
    let more = app.pasted.len() - 1;
    let mut lines = vec![
        Line::default(),
        shorten(&name, inner.width as usize).bold().into(),
        kind.dark_gray().into(),
        Line::default(),
    ];
    if more > 0 {
        lines.push(format!("{more} more after this").dark_gray().into());
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_settings(frame: &mut Frame, app: &App) {
    let Some(form) = &app.form else { return };
    let page = body(frame.area());
    let area = centered(page, 84, 17);
    let keys = [" ↑↓ move   Space change   Enter save   Esc cancel ", " Enter save   Esc cancel "];
    let keys = keys.iter().find(|keys| keys.width() + 2 <= area.width as usize).unwrap_or(&"");
    let block = panel(" Settings ".bold(), ACCENT).title_bottom(keys.dark_gray());
    let inner = window(frame, area, block);
    let width = inner.width as usize;

    let pointer = |has_focus: bool| if has_focus { "❯ ".fg(ACCENT).bold() } else { "  ".into() };
    let mut lines = Vec::new();
    for (i, (label, folder)) in ["Lossless folder", "Atmos folder"].iter().zip(&form.folders).enumerate() {
        let has_focus = form.focus == i;
        lines.push(label.dark_gray().into());
        lines.push(Line::from(vec![
            pointer(has_focus),
            text_end(folder, width.saturating_sub(3)).into(),
            if has_focus { "█".fg(ACCENT) } else { "".into() },
        ]));
        lines.push(Line::default());
    }
    let tick = if form.confirm_paste { "[✓] " } else { "[ ] " };
    lines.push(Line::from(vec![
        pointer(form.focus == form.folders.len()),
        tick.fg(ACCENT),
        "Ask before downloading pasted links".into(),
    ]));
    lines.push(Line::from(vec![
        pointer(form.focus == form.folders.len() + 1),
        "Covers  ".into(),
        format!("‹ {} ›", form.covers.label()).fg(ACCENT),
        "  Blocks work in every terminal".dark_gray(),
    ]));
    lines.push(Line::default());
    let (note, color) = if form.error.is_empty() {
        let note = "New folders are used from the next download on. Music you already have is not moved. \
                    Ctrl+U clears a folder.";
        (note, Color::DarkGray)
    } else {
        (form.error.as_str(), Color::Red)
    };
    lines.extend(wrap_words(note, width).into_iter().map(|l| Line::from(l.fg(color))));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_import(frame: &mut Frame, app: &App) {
    let area = centered(body(frame.area()), SEARCH_WIDTH, 9);
    let keys = [" Enter download all   Ctrl+U clear   Esc cancel ", " Enter   Esc "];
    let keys = keys.iter().find(|keys| keys.width() + 2 <= area.width as usize).unwrap_or(&"");
    let block = panel(" Download a list of links ".bold(), ACCENT).title_bottom(keys.dark_gray());
    let inner = window(frame, area, block);
    let width = inner.width as usize;
    let mut lines = vec![
        "A text file with Apple Music links, one or more per line".dark_gray().into(),
        Line::default(),
        Line::from(vec![
            "❯ ".fg(ACCENT).bold(),
            text_end(&app.import_path, width.saturating_sub(3)).into(),
            "█".fg(ACCENT),
        ]),
        Line::default(),
    ];
    let (note, color) = match app.import_error.as_str() {
        "" => ("Full path, as in ~/list.txt. Lines starting with # are skipped.", Color::DarkGray),
        "Reading..." => ("Reading...", Color::Yellow),
        error => (error, Color::Red),
    };
    lines.extend(wrap_words(note, width).into_iter().map(|l| Line::from(l.fg(color))));
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_discography(frame: &mut Frame, app: &App) {
    let area = centered(body(frame.area()), SEARCH_WIDTH, 12);
    let keys = [" ↑↓ move   Space change   ←→ format   Enter download   Esc cancel ", " Enter   Esc "];
    let keys = keys.iter().find(|keys| keys.width() + 2 <= area.width as usize).unwrap_or(&"");
    let artist = app.results.artist.as_deref().unwrap_or_default();
    let title = format!(" Everything by {} ", shorten(artist, 30));
    let block = panel(title.bold(), ACCENT).title(format_tabs(app)).title_bottom(keys.dark_gray());
    let inner = window(frame, area, block);
    let (albums, singles) = app.discography_counts();
    let labels = [
        format!("Albums ({albums})"),
        format!("Singles and EPs ({singles})"),
        "Skip clean versions when there's an explicit one".to_string(),
        "Skip what's complete in your library".to_string(),
    ];
    let form = &app.discography;
    let mut lines = vec![Line::default()];
    for (i, label) in labels.iter().enumerate() {
        let pointer = if form.focus == i { "❯ ".fg(ACCENT).bold() } else { "  ".into() };
        let tick = if form.options[i] { "[✓] " } else { "[ ] " };
        lines.push(Line::from(vec![pointer, tick.fg(ACCENT), shorten(label, inner.width as usize).into()]));
    }
    lines.push(Line::default());
    let count = app.discography_items().len();
    let plural = if count == 1 { "" } else { "s" };
    lines.push(format!("  Adds {count} download{plural}").bold().into());
    frame.render_widget(Paragraph::new(lines), inner);
}

/// The end of a text that is too long, as that's where typing happens.
fn text_end(text: &str, width: usize) -> String {
    let mut used = 0;
    let mut start = text.len();
    for (at, c) in text.char_indices().rev() {
        used += c.width().unwrap_or(0);
        if used > width {
            break;
        }
        start = at;
    }
    text[start..].to_string()
}

fn draw_results(frame: &mut Frame, app: &App, cover: Option<&Protocol>) {
    let area = window_area(frame);
    let title = match &app.results.artist {
        Some(artist) if !artist.is_empty() => format!(" {} ", shorten(artist, 40)),
        _ => format!(" Results for “{}” ", shorten(app.input.trim(), 30)),
    };
    let title = if app.input.trim().is_empty() && app.results.artist.is_none() {
        " Results ".to_string()
    } else {
        title
    };
    let marked = app.results.marked.len();
    let marked_keys = [
        format!(" {marked} marked   Enter download them   ←→ format   Space mark   Esc unmark all "),
        format!(" {marked} marked   Enter download them   Esc unmark all "),
        format!(" {marked} marked   Enter   Esc "),
    ];
    let options: Vec<&str> = if marked > 0 {
        marked_keys.iter().map(String::as_str).collect()
    } else if app.results.artist.is_some() {
        vec![
            " Enter select   Space mark   ←→ format   Shift+↑↓ section   Ctrl+A everything   Esc back ",
            " Enter select   Space mark   Ctrl+A everything   Esc back ",
            " Enter   Space mark   Esc back ",
            " Enter   Esc back ",
        ]
    } else {
        vec![
            " Enter select   Space mark   ←→ format   Shift+↑↓ section   Esc close ",
            " Enter select   Space mark   ←→ format   Esc close ",
            " Enter   Space mark   Esc close ",
            " Enter   Esc close ",
        ]
    };
    // A notice goes next to the keys.
    let notice_width = if app.notice.is_empty() { 0 } else { shorten(&app.notice, 30).width() + 3 };
    let keys = options
        .iter()
        .find(|keys| keys.width() + notice_width + 2 <= area.width as usize)
        .unwrap_or(&"");
    let mut block = panel(title.bold(), ACCENT).title(format_tabs(app));
    block = if app.notice.is_empty() || app.results.items.is_empty() {
        block.title_bottom(keys.dark_gray())
    } else {
        block
            .title_bottom(format!(" {} ", shorten(&app.notice, 30)).yellow())
            .title_bottom(Line::from(keys.dark_gray()).alignment(Alignment::Right))
    };
    let inner = window(frame, area, block);

    if app.searching || app.results.items.is_empty() {
        let message = if app.searching {
            "Searching...".to_string()
        } else {
            wrap(&app.notice, inner.width.max(1) as usize).join("\n")
        };
        let height = message.lines().count() as u16;
        let message = Paragraph::new(message.yellow()).alignment(Alignment::Center);
        frame.render_widget(message, centered(inner, inner.width, height));
        return;
    }

    let inner = draw_cover(frame, app, cover, inner);
    let width = inner.width as usize;
    let mut rows: Vec<Line> = Vec::new();
    let mut selected_row = 0;
    let marks: Vec<(String, Color)> = app.results.items.iter().map(|item| owned_mark(app.owned(item))).collect();
    // Only take room for marks when there are any.
    let has_marks = marks.iter().any(|(mark, _)| !mark.is_empty());
    // Room for Atmos tags once any album was checked.
    let has_atmos = app.results.items.iter().any(|item| app.atmos.contains_key(&item.album_id));
    for (i, (item, (owned, color))) in app.results.items.iter().zip(marks).enumerate() {
        let section = item.kind.section();
        if i == 0 || app.results.items[i - 1].kind.section() != section {
            if i > 0 {
                rows.push(Line::default());
            }
            rows.push(section.fg(ACCENT).bold().into());
        }
        let mark_width = if width >= 60 && has_marks { MARK_WIDTH } else { 0 };
        let atmos_width = if width >= 50 && has_atmos { 7 } else { 0 };
        let name_width = width.saturating_sub(6 + mark_width + atmos_width) / 2;
        let detail_width = width.saturating_sub(6 + name_width + mark_width + atmos_width);
        let is_selected = i == app.results.selected;
        let is_marked = app.results.marked.contains(&i);
        let marker = match (is_selected, is_marked) {
            (true, true) => " ▸● ".fg(ACCENT),
            (false, true) => "  ● ".fg(ACCENT),
            (true, false) => " ▸  ".fg(ACCENT),
            (false, false) => "    ".into(),
        };
        let atmos = match app.item_atmos(item) {
            Some(true) => "Atmos".cyan(),
            _ if is_selected && app.atmos.get(&item.album_id) == Some(&AtmosCheck::Checking) => "…".dark_gray(),
            _ => "".into(),
        };
        let row = Line::from(vec![
            marker,
            fit(&item.name, name_width).into(),
            "  ".into(),
            Span::styled(fit(&atmos.content, atmos_width), atmos.style),
            fit(&owned, mark_width).fg(color),
            fit(&item.detail, detail_width).dark_gray(),
        ]);
        rows.push(if is_selected {
            selected_row = rows.len();
            row.style(Style::new().bg(SELECTED).add_modifier(Modifier::BOLD))
        } else {
            row
        });
    }
    let room = inner.height as usize;
    let start = scroll(selected_row, rows.len(), room);
    let shown: Vec<Line> = rows.into_iter().skip(start).take(room).collect();
    frame.render_widget(Paragraph::new(shown), inner);
}

/// Running downloads with every song, then waiting ones, then the whole history.
fn draw_downloads_window(frame: &mut Frame, app: &App) {
    let area = window_area(frame);
    let rows = app.rows();
    let lines = list_lines(&rows);
    let left = app.queued().count();
    let finished = rows.iter().filter(|row| row.jobs.is_empty()).count();
    let mut title = vec![" Downloads ".bold()];
    if left > 0 {
        title.push(format!("{} · ", batch_count(app).trim_end()).fg(ACCENT));
    }
    title.push(format!("{finished} in history ").dark_gray());
    let notice_width = if app.notice.is_empty() { 0 } else { shorten(&app.notice, 30).width() + 3 };
    let is_failed = app.list_position(&rows, &lines).is_some_and(|at| {
        let row = &rows[lines[at].0];
        row.jobs.is_empty() && row.records.iter().any(|r| r.state.is_problem())
    });
    let options: &[&str] = if is_failed {
        &[" ↑↓ move   Enter retry   Esc close ", " Enter retry   Esc close ", " Esc close "]
    } else if left > 0 {
        &[
            " ↑↓ move   Enter download again   Ctrl+X cancel   Ctrl+D details   Esc close ",
            " Enter again   Ctrl+X cancel   Esc close ",
            " Esc close ",
        ]
    } else {
        &[" ↑↓ move   Enter download again   Esc close ", " Enter again   Esc close ", " Esc close "]
    };
    let keys = options.iter().find(|k| k.width() + notice_width + 2 <= area.width as usize).unwrap_or(&"");
    let mut block = panel(Line::from(title), ACCENT)
        .title_bottom(Line::from(keys.dark_gray()).right_aligned());
    if !app.notice.is_empty() {
        block = block.title_bottom(format!(" {} ", shorten(&app.notice, 30)).yellow());
    }
    let inner = window(frame, area, block);
    let Some(focus) = app.list_position(&rows, &lines) else {
        let message = Paragraph::new("Nothing downloaded yet".yellow()).centered();
        frame.render_widget(message, centered(inner, inner.width, 1));
        return;
    };
    let width = inner.width as usize;
    let selected = &rows[lines[focus].0];

    // What went wrong with the highlighted download, if it's finished.
    let mut about: Vec<Line> = Vec::new();
    let mut records = if selected.jobs.is_empty() { selected.records.clone() } else { Vec::new() };
    records.retain(|r| !matches!(r.state, JobState::Done(_)));
    records.sort_by_key(|r| r.format != Format::Lossless);
    for record in records {
        let label = format!("{:<9}", record.format.label());
        let text = explain(record.format, &record.state, &record.failures);
        for (i, part) in wrap_words(&text, width.saturating_sub(9)).into_iter().enumerate() {
            let start = if i == 0 { label.clone() } else { " ".repeat(9) };
            about.push(Line::from(vec![start.fg(ACCENT), part.into()]));
        }
        if matches!(record.state, JobState::Unavailable(_)) {
            continue; // the same for every song
        }
        for failure in record.failures.iter().take(5) {
            let text = format!("         {}: {}", failure.song, failure.reason);
            about.push(shorten(&text, width).dark_gray().into());
        }
        if record.failures.len() > 5 {
            about.push(format!("         and {} more songs", record.failures.len() - 5).dark_gray().into());
        }
    }
    // The list keeps at least half the window.
    let about_height = (about.len() as u16).min(inner.height.saturating_sub(4) / 2);
    let legend_height = u16::from(inner.height >= 8);
    let gap = u16::from(about_height > 0);
    let [list, _, about_area, legend] = Layout::vertical([
        Constraint::Min(0),
        Constraint::Length(gap),
        Constraint::Length(about_height),
        Constraint::Length(legend_height),
    ])
    .areas(inner);

    let room = list.height as usize;
    let start = scroll(focus, lines.len(), room);
    let shown: Vec<Line> = lines
        .iter()
        .enumerate()
        .skip(start)
        .take(room)
        .map(|(i, (row, part))| {
            let line = list_line(&rows[*row], *part, app, width);
            if i == focus { line.bg(SELECTED).bold() } else { line }
        })
        .collect();
    frame.render_widget(Paragraph::new(shown), list);
    frame.render_widget(Paragraph::new(about), about_area);
    frame.render_widget(Line::from(shorten(LEGEND, width).dark_gray()), legend);
}

fn draw_sign_in(frame: &mut Frame, app: &App) {
    let form = &app.sign_in;
    let keys = match form.stage {
        Stage::Form if !app.signed_in => " Enter sign in   Esc continue without signing in ",
        Stage::Form => " Tab next field   Enter sign in   Esc close ",
        Stage::Code(_) => " Enter confirm   Esc cancel ",
        Stage::Working(_) => " Esc cancel ",
        Stage::Done => " Enter close ",
    };
    let page = body(frame.area());
    let area = centered(page, SIGN_IN_WIDTH, SIGN_IN_HEIGHT);
    let block = panel(" Sign in to Apple Music ".bold(), ACCENT).title_bottom(keys.dark_gray());
    let inner = window(frame, area, block);
    let width = inner.width as usize;

    // The end of the text stays visible, followed by a cursor.
    let field = |label: &str, text: &str, has_focus: bool| {
        let room = width.saturating_sub(14);
        let skip = text.chars().count().saturating_sub(room);
        let shown: String = text.chars().skip(skip).collect();
        Line::from(vec![
            if has_focus { format!("{label:<10} ❯ ").fg(ACCENT).bold() } else { format!("{label:<10}   ").into() },
            shown.into(),
            if has_focus { "█".fg(ACCENT) } else { "".into() },
        ])
    };
    let mut lines = vec![Line::default()];
    match &form.stage {
        Stage::Form => {
            let hidden = "•".repeat(form.password.as_str().chars().count());
            lines.push(field("Apple ID", &form.user, !form.on_password));
            lines.push(Line::default());
            lines.push(field("Password", &hidden, form.on_password));
            lines.push(Line::default());
            if form.error.is_empty() {
                let note = if app.signed_in {
                    "Your password goes straight to the wrapper and isn't saved."
                } else {
                    "Needed for downloads only. Your password goes straight to the wrapper and isn't saved."
                };
                lines.extend(wrap_words(note, width).into_iter().map(|l| l.dark_gray().into()));
            } else {
                lines.extend(wrap_words(&form.error, width).into_iter().map(|l| l.red().into()));
            }
        }
        Stage::Code(_) => {
            lines.push("Enter the code Apple sent to your devices".into());
            lines.push(Line::default());
            lines.push(field("Code", &form.code, true));
            lines.push(Line::default());
            lines.push(format!("{} seconds left", form.time_left().as_secs()).dark_gray().into());
        }
        Stage::Working(message) => lines.push(message.yellow().into()),
        Stage::Done => lines.push("✓ Signed in".green().into()),
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn draw_logs(frame: &mut Frame, app: &App) {
    let area = window_area(frame);
    let block = panel(" Logs ".bold(), ACCENT).title_bottom(" Esc close ".dark_gray());
    let inner = window(frame, area, block);
    let sections = [
        ("Errors", &app.errors, Color::Red),
        ("Downloader (app/amdl.log)", &app.output, Color::Reset),
        ("Wrapper (app/wrapper.log)", &app.wrapper_log, Color::Reset),
    ];
    let areas: [Rect; 3] = Layout::vertical([Constraint::Fill(1); 3]).areas(inner);
    for ((title, log, color), area) in sections.into_iter().zip(areas) {
        let room = (area.height as usize).saturating_sub(1);
        let mut lines = vec![Line::from(title.fg(ACCENT).bold())];
        lines.extend(last_lines(log, area.width as usize, room).into_iter().map(|l| l.fg(color).into()));
        frame.render_widget(Paragraph::new(lines), area);
    }
}

fn draw_confirm(frame: &mut Frame) {
    let area = centered(frame.area(), 46, 5);
    let block = panel(" Quit? ".bold(), Color::Yellow);
    let inner = window(frame, area, block);
    let text = vec![
        Line::from("Downloads are not finished."),
        Line::default(),
        Line::from("Ctrl+C quit   Esc stay".dark_gray()),
    ];
    frame.render_widget(Paragraph::new(text).alignment(Alignment::Center), inner);
}

/// The newest lines that fit, wrapped so that long errors can be read in full.
fn last_lines(log: &VecDeque<String>, width: usize, room: usize) -> Vec<String> {
    if log.is_empty() {
        return vec!["  nothing yet".to_string()];
    }
    let mut wrapped: VecDeque<String> = VecDeque::new();
    for line in log.iter().rev() {
        if wrapped.len() >= room {
            break;
        }
        for part in wrap_words(line, width.saturating_sub(2)).into_iter().rev() {
            wrapped.push_front(format!("  {part}"));
        }
    }
    let extra = wrapped.len().saturating_sub(room);
    wrapped.into_iter().skip(extra).collect()
}

fn draw_top_bar(frame: &mut Frame, app: &App, area: Rect) {
    let (color, text) = match &app.wrapper {
        _ if !app.signed_in && !app.sign_in.is_active() => (Color::Yellow, "not signed in"),
        Status::Starting if app.sign_in.is_active() => (Color::Yellow, "signing in"),
        Status::Starting => (Color::Yellow, app.wrapper_note.as_deref().unwrap_or("wrapper starting")),
        Status::Ready => (Color::Green, "wrapper ready"),
        Status::Failed(_) => (Color::Red, "wrapper stopped (Ctrl+R)"),
    };
    let mut status = vec![" ● ".fg(color), text.to_string().into()];
    if app.error_count > 0 {
        let plural = if app.error_count == 1 { "" } else { "s" };
        status.push(format!("  {} error{plural}", app.error_count).red());
    }
    let status = Line::from(status);
    let keys: &[&str] = if app.is_busy() {
        &[
            "Ctrl+X cancel   Ctrl+P settings   Ctrl+L logs   Ctrl+C quit ",
            "Ctrl+X cancel   Ctrl+C quit ",
            "Ctrl+C quit ",
        ]
    } else {
        &[
            "Ctrl+P settings   Ctrl+S sign in   Ctrl+R retry   Ctrl+L logs   Ctrl+C quit ",
            "Ctrl+P settings   Ctrl+S sign in   Ctrl+C quit ",
            "Ctrl+C quit ",
        ]
    };
    let [left, right] =
        Layout::horizontal([Constraint::Length(status.width() as u16 + 2), Constraint::Min(0)])
            .areas(area);
    frame.render_widget(status, left);
    let size = frame.area();
    if size.width < GOOD_SIZE.0 || size.height < GOOD_SIZE.1 {
        let (width, height) = GOOD_SIZE;
        let options = [
            format!("Small window {}×{}: some parts are hidden. {width}×{height} or more works best ", size.width, size.height),
            format!("Small window: {width}×{height} works best "),
            format!("Small: {width}×{height} is best "),
            "Small window ".to_string(),
        ];
        if let Some(warning) = options.iter().find(|w| w.width() <= right.width as usize) {
            frame.render_widget(Line::from(warning.clone().yellow()).alignment(Alignment::Right), right);
        }
        return;
    }
    if let Some(keys) = keys.iter().find(|keys| keys.width() <= right.width as usize) {
        frame.render_widget(Line::from(keys.dark_gray()).alignment(Alignment::Right), right);
    }
}

/// The first row to show so that `focus` is visible.
fn scroll(focus: usize, total: usize, room: usize) -> usize {
    focus.saturating_sub(room / 2).min(total.saturating_sub(room))
}

/// Cut text that is wider than `width`, marking it with "…".
fn shorten(text: &str, width: usize) -> String {
    if text.width() <= width {
        return text.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w + 1 > width {
            break;
        }
        out.push(c);
        used += w;
    }
    if width > 0 {
        out.push('…');
    }
    out
}

/// Pad or shorten text to an exact width on screen.
fn fit(text: &str, width: usize) -> String {
    let mut out = shorten(text, width);
    out.push_str(&" ".repeat(width.saturating_sub(out.width())));
    out
}

/// Wrap between words where possible.
fn wrap_words(text: &str, width: usize) -> Vec<String> {
    let mut lines: Vec<String> = vec![String::new()];
    for word in text.split_whitespace().flat_map(|word| wrap(word, width.max(1))) {
        let line = lines.last_mut().expect("never empty");
        if line.is_empty() {
            *line = word;
        } else if line.width() + 1 + word.width() <= width {
            line.push(' ');
            line.push_str(&word);
        } else {
            lines.push(word);
        }
    }
    lines
}

fn wrap(text: &str, width: usize) -> Vec<String> {
    let mut lines = vec![String::new()];
    let mut used = 0;
    for c in text.chars() {
        let w = c.width().unwrap_or(0);
        if used + w > width {
            lines.push(String::new());
            used = 0;
        }
        lines.last_mut().expect("never empty").push(c);
        used += w;
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::super::app::tests::{ctrl, list_songs, new_app, press, searched, type_text};
    use super::*;
    use crate::tui::app::Update;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;
    use ratatui::crossterm::event::KeyCode;

    fn screen(app: &App, width: u16, height: u16) -> String {
        let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
        terminal.draw(|frame| draw(frame, app, None)).unwrap();
        let text = terminal.backend().to_string();
        println!("{text}");
        text
    }

    fn assert_shows(text: &str, expected: &[&str]) {
        for expected in expected {
            assert!(text.contains(expected), "{expected}");
        }
    }

    fn downloading() -> App {
        let mut app = searched();
        app.set_wrapper(Status::Ready);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Enter);
        list_songs(&mut app, action, &["One", "Two"]);
        press(&mut app, KeyCode::Enter);
        app.set_job_state(0, JobState::Done("12/12 tracks".into()));
        app.set_job_state(1, JobState::Unavailable("not available in this format".into()));
        app.set_job_state(2, JobState::Running);
        app.jobs[2].progress = Progress {
            total: 4,
            songs: vec![
                Song { name: "01. One".into(), size: "30 MB".into(), result: Some(SongResult::Done), ..Song::default() },
                Song { name: "02. 夜に駆ける".into(), result: Some(SongResult::Failed("429".into())), ..Song::default() },
                Song {
                    name: "03. Name".into(),
                    quality: "24-bit / 48000 Hz".into(),
                    size: "37 MB".into(),
                    speed: "9.3 MB/s".into(),
                    percent: Some(68),
                    result: None,
                },
            ],
        };
        app
    }

    #[test]
    fn every_line_fits() {
        let mut app = downloading();
        app.jobs[2].title = "夜".repeat(60);
        app.set_job_state(3, JobState::Failed(format!("0/4 tracks: {}", "reason ".repeat(30))));
        for width in 0..160 {
            let mut lines = download_rows(&app, width);
            let rows = app.rows();
            lines.extend(list_lines(&rows).iter().map(|(row, part)| list_line(&rows[*row], *part, &app, width)));
            let song = app.jobs[2].progress.songs.iter().map(|song| song_line(song, width));
            for line in lines.into_iter().chain(song) {
                let least = CHECKS_WIDTH + 2; // below this the window cuts it off
                assert!(line.width() <= width.max(least), "{} > {width}: {line}", line.width());
            }
        }
    }

    #[test]
    fn front_page() {
        let text = screen(&new_app(), 90, 24);
        assert_shows(&text, &["Search or paste a link", " Lossless ", "wrapper starting"]);
        assert_shows(&text, &LOGO);
        let row = |part: &str| text.lines().position(|l| l.contains(part)).unwrap();
        assert!(row(LOGO[3]) < row("Search or paste"), "the logo is above the search box");
    }

    #[test]
    fn results_window() {
        let text = screen(&searched(), 90, 24);
        assert_shows(&text, &["Results for “name”", "SONGS", "▸  Song", "ALBUMS", "ARTISTS", "Esc close"]);
    }

    #[test]
    fn downloads() {
        let mut app = downloading();
        assert_shows(&screen(&app, 100, 28), &["Added 2 downloads"]);
        press(&mut app, KeyCode::Esc);
        let text = screen(&app, 100, 28);
        assert_shows(
            &text,
            &["Downloads", "2 of 4 done", "Lossless ✓  Atmos –", "no Atmos version", "Lossless ▶  Atmos ·", "just now", LOGO[0]],
        );
        assert_shows(&text, &["3/4 03. Name", "━━━", " 68%", "9.3 MB/s", "37 MB", "24-bit / 48000 Hz"]);
        assert!(!text.contains("SONGS"));
    }

    #[test]
    fn history_window() {
        let mut app = new_app();
        for i in 0..40 {
            app.paste(&format!("https://music.apple.com/us/album/10{i:02}"));
        }
        app.cancel_pending();
        let text = screen(&app, 100, 30);
        assert_shows(&text, &["album 1039", "album 1032", "↓ all history"]);
        assert!(!text.contains("album 1031"), "the front page only shows the latest");
        press(&mut app, KeyCode::Down);
        assert_shows(&screen(&app, 100, 30), &["Downloads 40 in history", "album 1034", "Enter download again"]);
        for _ in 0..4 {
            press(&mut app, KeyCode::PageDown);
        }
        assert_shows(&screen(&app, 100, 30), &["album 1000"]);
    }

    #[test]
    fn downloads_window() {
        let mut app = downloading();
        app.set_job_state(3, JobState::Failed("429".into()));
        for i in 0..40 {
            app.paste(&format!("https://music.apple.com/us/album/10{i:02}"));
        }
        let first = app.jobs.len() - 80;
        for id in first..app.jobs.len() {
            app.set_job_state(id, JobState::Cancelled);
        }
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Down);
        let text = screen(&app, 100, 30);
        assert_shows(&text, &["LOSSLESS  2 of 4 finished", "✓ 01. One", "3/4 03. Name", " 68%", "1 more to go", "Ctrl+X cancel"]);
        assert_shows(&text, &["of 84 done · 41 in history", "album 1039"]);
        for _ in 0..10 {
            press(&mut app, KeyCode::PageDown);
        }
        assert_shows(&screen(&app, 100, 30), &["album 1000", "no Atmos version"]);
        for (width, height) in [(200, 60), (80, 24), (40, 12), (30, 8)] {
            assert_shows(&screen(&app, width, height), &["Esc close"]);
        }
        assert_shows(&screen(&app, 50, 14), &["Small: 60×18 is best"]);
        assert_shows(&screen(&app, 100, 17), &["Small window 100×17: some parts are hidden"]);
        assert!(!screen(&app, 100, 18).contains("Small window"));
        assert_shows(&screen(&app, 20, 8), &["Window too small", "(20×8)"]);
        for (width, height) in [(20, 5), (10, 3), (1, 1), (3, 30)] {
            screen(&app, width, height);
        }
        press(&mut app, KeyCode::Esc);
        assert_shows(&screen(&app, 100, 30), &[LOGO[0]]);
    }

    #[test]
    fn explained_history() {
        let mut app = downloading();
        app.set_job_state(2, JobState::Partial("3/4 tracks: 429".into()));
        app.set_job_state(3, JobState::Cancelled);
        press(&mut app, KeyCode::Esc);
        assert_shows(&screen(&app, 100, 30), &["Lossless !  Atmos ○", "3/4 tracks", "↳ Some songs were not saved. Apple is"]);
        press(&mut app, KeyCode::Down);
        assert_shows(
            &screen(&app, 100, 40),
            &["Apple is limiting requests.", ": 429", "Stopped before it finished", "○ cancelled"],
        );
    }

    #[test]
    fn details_window() {
        let mut app = downloading();
        press(&mut app, KeyCode::Esc);
        ctrl(&mut app, 'd');
        let text = screen(&app, 100, 30);
        assert_shows(&text, &["LOSSLESS  2 of 4 finished", "✓ 01. One", "30 MB", "▶ 03. Name", "68%", "1 more to go", "ATMOS  waiting"]);
        app.jobs[2].progress.songs = vec![Song { name: "Song".into(), ..Song::default() }; 99];
        app.jobs[2].progress.songs[98].name = "Current".into();
        assert_shows(&screen(&app, 80, 24), &["Current"]);
        for _ in 0..10 {
            press(&mut app, KeyCode::PageUp);
        }
        assert_shows(&screen(&app, 80, 24), &["LOSSLESS"]);
    }

    #[test]
    fn song_picker() {
        let mut app = searched();
        press(&mut app, KeyCode::Down);
        let action = press(&mut app, KeyCode::Enter);
        assert_shows(&screen(&app, 100, 30), &["Loading songs"]);
        list_songs(&mut app, action, &["One", "Two"]);
        press(&mut app, KeyCode::Char(' '));
        let text = screen(&app, 120, 30);
        assert_shows(&text, &["Album 1/2", "[ ]   1  One", "[✓]   2  Two", "3:21", "Only 2 of 3", "a all or none"]);
    }

    #[test]
    fn settings_and_confirm_windows() {
        let mut app = new_app();
        app.folders = ["/music/lossless".into(), format!("/{}/end", "x".repeat(200))];
        ctrl(&mut app, 'p');
        assert_shows(&screen(&app, 100, 30), &["❯ /music/lossless█", "/end", "[ ] Ask before", "Ctrl+U clears"]);
        press(&mut app, KeyCode::Esc);
        app.settings.confirm_paste = true;
        app.paste("https://music.apple.com/us/album/11 https://music.apple.com/us/album/22?i=33");
        assert_shows(&screen(&app, 100, 30), &["Download this?", "Whole album", "1 more after this"]);
        press(&mut app, KeyCode::Esc);
        assert_shows(&screen(&app, 100, 30), &["Song"]);
    }

    #[test]
    fn warnings_in_the_footer() {
        let mut app = new_app();
        app.wrapper_note = Some("wrapper is taking longer than usual (24s)".into());
        assert_shows(&screen(&app, 100, 30), &["longer than usual (24s)", "Ctrl+C quit"]);
        app.signed_in = false;
        assert_shows(&screen(&app, 100, 30), &["not signed in"]);
        app.paste("https://music.apple.com/us/album/11");
        assert_shows(&screen(&app, 100, 30), &["Esc continue without signing in", "Needed for downloads only"]);
    }

    #[test]
    fn sign_in_window() {
        let mut app = new_app();
        ctrl(&mut app, 's');
        type_text(&mut app, "me@example.com");
        press(&mut app, KeyCode::Tab);
        type_text(&mut app, "secret");
        let text = screen(&app, 100, 30);
        assert_shows(&text, &["Sign in to Apple Music", "me@example.com", "••••••█"]);
        assert!(!text.contains("secret"));
    }

    #[test]
    fn small_and_tiny_terminals() {
        let mut app = downloading();
        press(&mut app, KeyCode::Esc);
        let text = screen(&app, 60, 15);
        assert_shows(&text, &["Search or paste", "❯ name", "68%", "wrapper ready"]);
        type_text(&mut app, &"夜".repeat(80));
        ctrl(&mut app, 'd');
        ctrl(&mut app, 'p');
        app.picker = None;
        let sizes = [(200, 60), (80, 24), (40, 12), (20, 5), (10, 3), (1, 1), (3, 30)];
        for (width, height) in sizes {
            for window in [Window::Details, Window::Settings, Window::Confirm, Window::Songs, Window::Import, Window::Discography] {
                app.open(window);
                screen(&app, width, height);
            }
        }
        for _ in 0..6 {
            press(&mut app, KeyCode::Esc);
        }
        for (width, height) in sizes {
            for (results, logs, quit) in
                [(false, false, false), (true, false, false), (true, true, false), (false, false, true)]
            {
                press(&mut app, KeyCode::Esc);
                for (wanted, window) in
                    [(results, Window::Results), (logs, Window::Logs), (quit, Window::SignIn), (logs, Window::Downloads)]
                {
                    if wanted {
                        app.open(window);
                    }
                }
                app.confirm_quit = quit;
                screen(&app, width, height);
                app.confirm_quit = false;
            }
        }
    }

    #[test]
    fn marks_atmos_and_bulk_windows() {
        let mut app = searched();
        press(&mut app, KeyCode::Char(' '));
        let track = |name: &str, atmos| crate::formats::Track { name: name.into(), atmos };
        app.update(Update::Atmos { album_id: 22, result: Ok(vec![track("One", true), track("Two", false)]) });
        let text = screen(&app, 100, 30);
        assert_shows(&text, &["● Song", "▸  Album", "1 marked   Enter download them"]);
        let album_row = text.lines().find(|l| l.contains("▸  Album")).unwrap();
        assert!(album_row.contains("Atmos"), "{album_row}");
        let song_row = text.lines().find(|l| l.contains("● Song")).unwrap();
        assert!(!song_row.contains("Atmos"), "not known for its album: {song_row}");

        let action = press(&mut app, KeyCode::Enter);
        assert!(action.is_none(), "the marked song is queued");
        app.results.selected = 1;
        let action = press(&mut app, KeyCode::Enter);
        list_songs(&mut app, action, &["One", "Two"]);
        let text = screen(&app, 100, 30);
        assert_shows(&text, &["Atmos 1 of 2", "One", "Atmos"]);
        press(&mut app, KeyCode::Esc);

        ctrl(&mut app, 'f');
        type_text(&mut app, "~/list.txt");
        assert_shows(&screen(&app, 100, 30), &["Download a list of links", "❯ ~/list.txt", "Lines starting with #"]);
        press(&mut app, KeyCode::Esc);

        app.results.artist = Some("Someone".into());
        ctrl(&mut app, 'a');
        assert_shows(&screen(&app, 100, 30), &["Everything by Someone", "Albums (0)", "Singles and EPs (1)", "Adds 1 download"]);
    }

    #[test]
    fn logs() {
        let mut app = downloading();
        app.set_wrapper(Status::Failed(format!("Wrapper stopped {}the end", "x".repeat(90))));
        app.open(Window::Logs);
        let text = screen(&app, 80, 20);
        assert_shows(&text, &["the end", "1 error", "wrapper stopped"]);
    }

    #[test]
    fn fitting() {
        assert_eq!(fit("abc", 5), "abc  ");
        assert_eq!(fit("abcdef", 4), "abc…");
        assert_eq!(fit("夜夜夜", 4), "夜… ");
        assert_eq!(fit("abc", 0), "");
    }
}
