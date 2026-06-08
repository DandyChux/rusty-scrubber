use ratatui::prelude::*;

pub fn draw_ui(frame: &mut Frame, app: &mut app::App) {
    let chunks = Layout::default()
        .constraints([Constraint::Percentage(100)])
        .split(frame.size());

    frame.render_widget(ratatui::widgets::Block::default(), chunks[0]);
}
