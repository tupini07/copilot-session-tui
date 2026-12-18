//! The box a broadcast is typed in. What a broadcast is, and who gets it when, is in
//! [`crate::broadcast`]; this draws the line being typed and, under it, where it would
//! go if Enter were pressed now.

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::Frame;
use unicode_width::UnicodeWidthStr;

use crate::app::App;

pub fn draw(f: &mut Frame, app: &App) {
    let Some(composer) = app.broadcast.as_ref() else {
        return;
    };
    let theme = app.theme();
    let screen = f.area();
    let width = screen
        .width
        .saturating_sub(8)
        .clamp(40, 100)
        .min(screen.width);
    let height = 9.min(screen.height);
    let area = Rect::new(
        screen.x + (screen.width - width) / 2,
        screen.y + (screen.height - height) / 2,
        width,
        height,
    );
    super::popups::prepare_popup(f, area, theme);

    let inner_width = width.saturating_sub(2) as usize;
    // "  > " in front and the cursor block behind.
    let room = inner_width.saturating_sub(6);
    let muted = Style::default().fg(theme.muted);
    let key = |name: &'static str| {
        Span::styled(
            name,
            Style::default()
                .fg(theme.accent_alt)
                .add_modifier(Modifier::BOLD),
        )
    };

    let typed = if composer.text.is_empty() {
        Span::styled("What every open session should know", muted)
    } else {
        Span::raw(tail(&composer.text, room))
    };
    let mut input = vec![Span::raw("  > ")];
    if composer.text.is_empty() {
        input.push(cursor(app));
        input.push(Span::raw(" "));
        input.push(typed);
    } else {
        input.push(typed);
        input.push(cursor(app));
    }

    let block = Block::default()
        .title(" Broadcast to every open session ")
        .borders(Borders::ALL)
        .style(super::popups::surface_style(theme))
        .border_style(Style::default().fg(theme.accent_alt));
    let inner = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(
        Paragraph::new(vec![Line::from(""), Line::from(input)])
            .style(super::popups::surface_style(theme)),
        Rect::new(inner.x, inner.y, inner.width, inner.height.min(2)),
    );
    // Its own area, set in from the border, so a forecast that needs a second row
    // starts that row under the first rather than against the frame.
    if inner.height > 4 {
        f.render_widget(
            Paragraph::new(Span::styled(app.broadcast_forecast().forecast(), muted))
                .style(super::popups::surface_style(theme))
                .wrap(Wrap { trim: true }),
            Rect::new(
                inner.x + 2,
                inner.y + 3,
                inner.width.saturating_sub(4),
                (inner.height - 4).min(2),
            ),
        );
    }
    if inner.height > 0 {
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::raw("  "),
                key("Enter"),
                Span::raw(" send   "),
                key("Esc"),
                Span::raw(" cancel"),
            ]))
            .style(super::popups::surface_style(theme)),
            Rect::new(inner.x, inner.y + inner.height - 1, inner.width, 1),
        );
    }
}

fn cursor(app: &App) -> Span<'static> {
    let theme = app.theme();
    Span::styled(
        " ",
        Style::default().bg(super::foreground_on(theme, theme.surface)),
    )
}

/// The end of the text that fits, since that is where the typing happens.
fn tail(text: &str, room: usize) -> String {
    if text.width() <= room {
        return text.to_string();
    }
    let mut kept = String::new();
    let mut width = 1;
    for character in text.chars().rev() {
        let wide = unicode_width::UnicodeWidthChar::width(character).unwrap_or(0);
        if width + wide > room {
            break;
        }
        width += wide;
        kept.insert(0, character);
    }
    format!("…{kept}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_message_longer_than_the_box_shows_its_end_where_the_typing_is() {
        assert_eq!(tail("short", 20), "short");
        let shown = tail("the PC restarted after a power outage", 12);
        assert_eq!(shown, "…ower outage");
        assert!(shown.width() <= 12);
    }
}
