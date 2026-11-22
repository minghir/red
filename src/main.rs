mod ai_chat;
mod app;
mod editor;
mod explorer;
mod file_ops;
mod syntax;
mod terminal;
pub mod cortex_chat;

fn main() -> eframe::Result {
    let _ = dotenvy::dotenv();
    app::run()
}