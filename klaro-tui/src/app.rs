use ratatui::prelude::*;

pub struct App {
    pub lazy_data: lazy_data::LazyData,
    pub selected_index: usize,
    pub input_mode: InputMode,
    pub input_text: String,
    pub scroll_offset: usize,
}

impl App {
    pub fn new() -> Self {
        Self {
            lazy_data: lazy_data::LazyData::new(),
            selected_index: 0,
            input_mode: InputMode::Normal,
            input_text: String::new(),
            scroll_offset: 0,
        }
    }
}

pub fn run_app(app: &mut App, frame: &mut Frame) {
    loop {}
}
