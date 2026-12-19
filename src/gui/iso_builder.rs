use super::{egui, Answer, Cx};
pub(super) struct IsoBuilderTab;
impl IsoBuilderTab {
    pub fn new(_flavour: &'static str) -> Self {
        Self
    }
    pub fn answer(&mut self, _key: &str, _answer: Answer) {}
    pub fn set_source(&mut self, _path: String, _cx: &mut Cx) {}
    pub fn ui(&mut self, ui: &mut egui::Ui, _cx: &mut Cx) {
        ui.label("Not ported yet");
    }
}
