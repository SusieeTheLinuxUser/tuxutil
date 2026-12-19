use super::{egui, Answer, Cx};
pub(super) struct FlashTab;
impl FlashTab {
    pub fn new() -> Self {
        Self
    }
    pub fn answer(&mut self, _key: &str, _answer: Answer) {}
    pub fn set_image(&mut self, _path: String) {}
    pub fn refresh(&mut self, _cx: &mut Cx) {}
    pub fn ui(&mut self, ui: &mut egui::Ui, _cx: &mut Cx) {
        ui.label("Not ported yet");
    }
}
