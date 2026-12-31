pub mod apps;
pub mod ax;
pub mod capture;
pub mod console;
pub mod hooks;
pub mod input;
pub mod keys;
pub mod mic;
pub mod pdf;
pub mod permissions;
pub mod process;
pub mod speaker;
pub mod ui;
pub mod update;

pub fn prepare() {
    // Set on the system-wide element, the time limit holds for every element of every app.
    // Without it one hung window costs six seconds per question.
    ax::El::everything();
}
