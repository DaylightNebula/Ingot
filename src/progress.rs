use std::{
    env, io::{self, IsTerminal}, sync::{Mutex, MutexGuard, OnceLock, PoisonError}, time::{Duration, Instant}
};

/// How many characters the filled part of a bar can have.
const BAR_WIDTH: usize = 25;

/// Goes to the start of the line and clears it.
const CLEAR_LINE: &str = "\r\x1b[K";

/// The bar that is shown at the moment, there is none unless the messages go to a terminal.
static BAR: Mutex<Option<Bar>> = Mutex::new(None);

/// A line that always stays below every message and shows how far something is.
///
/// Fields:
/// * title: What is done.
/// * done: How many parts are finished.
/// * total: How many parts there are.
/// * active: Names of the parts that are worked on, the oldest is first.
#[derive(Debug, Default)]
struct Bar {
    title: String,
    done: usize,
    total: usize,
    active: Vec<String>
}

/// Shows a bar until it is dropped, does nothing without a terminal.
///
/// Fields:
/// * is_shown: Whether there is a bar.
#[derive(Debug)]
pub struct Progress {
    is_shown: bool
}

/// Shows a name in the bar until it is dropped.
///
/// Fields:
/// * name: The name.
#[derive(Debug)]
pub struct ActiveWork {
    name: String
}

impl Bar {
    /// Creates the text of the bar, without a line break at the end.  A terminal that is too small cuts it.
    fn render(&self) -> String {
        let Self { title, done, total, active } = self;
        let filled = done * BAR_WIDTH / (*total).max(1);
        let bar = format!("{}>", "=".repeat(filled));
        let names = if active.is_empty() { String::new() } else { format!(": {}", active.join(", ")) };
        format!("\x1b[?7l{title} [{bar:<width$}] {done}/{total}{names}\x1b[?7h", width = BAR_WIDTH + 1)
    }
}

impl Progress {
    /// Starts to show a bar, there can only be one at a time.
    ///
    /// # Parameters
    /// * title: What is done.
    /// * total: How many parts it has.
    pub fn start(title: &str, total: usize) -> Self {
        // the output of tests does not go to the terminal, even if there is one
        let is_shown = total > 0 && !cfg!(test) && env::var_os("CI").is_none() && supports_escapes();
        if is_shown {
            *lock_bar() = Some(Bar { title: title.to_string(), total, ..Default::default() });
            show_message("");
        }
        Self { is_shown }
    }

    /// Shows that one more part is finished.
    pub fn advance(&self) { change_bar(|bar| bar.done += 1); }
}

impl Drop for Progress {
    /// Removes the bar.
    fn drop(&mut self) {
        if self.is_shown && lock_bar().take().is_some() { eprint!("{CLEAR_LINE}"); }
    }
}

impl ActiveWork {
    /// Starts to show a name in the bar.
    ///
    /// # Parameters
    /// * name: What is worked on.
    pub fn start(name: String) -> Self {
        change_bar(|bar| bar.active.push(name.clone()));
        Self { name }
    }
}

impl Drop for ActiveWork {
    /// Removes the name.
    fn drop(&mut self) {
        change_bar(|bar| if let Some(index) = bar.active.iter().position(|name| *name == self.name) { bar.active.remove(index); });
    }
}

/// Shows a message to the user, above the bar if there is one.
///
/// Everything goes to stderr, stdout is only for the programs that ingot starts.  Use this for everything
/// that can happen while a bar is shown.
///
/// # Parameters
/// * text: One or more lines, all of them stay together.
pub fn show_message(text: &str) {
    let line_break = if text.is_empty() || text.ends_with('\n') { "" } else { "\n" };
    match &*lock_bar() {
        Some(bar) => eprint!("{CLEAR_LINE}{text}{line_break}{}", bar.render()),
        None => eprint!("{text}{line_break}")
    }
}

/// Gets the time since the first call of this function, `main` does that at its start.
pub fn elapsed() -> Duration {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed()
}

/// Describes a duration like cargo does, for example `0.25s` or `2m 05s`.
///
/// # Parameters
/// * duration: Time to describe.
pub fn describe_duration(duration: Duration) -> String {
    let seconds = duration.as_secs();
    if seconds >= 60 { format!("{}m {:02}s", seconds / 60, seconds % 60) } else { format!("{:.2}s", duration.as_secs_f64()) }
}

/// Checks if messages go to a terminal that understands colors and other escape codes.
pub fn supports_escapes() -> bool {
    let term = env::var_os("TERM");
    let is_old_console = cfg!(windows) && term.is_none() && env::var_os("WT_SESSION").is_none();
    io::stderr().is_terminal() && term.is_none_or(|term| term != "dumb") && !is_old_console
}

/// Gets the bar, a panic in another thread does not matter for it.
fn lock_bar() -> MutexGuard<'static, Option<Bar>> { BAR.lock().unwrap_or_else(PoisonError::into_inner) }

/// Changes the bar and draws it again, if there is one.
fn change_bar(change: impl FnOnce(&mut Bar)) {
    let mut bar = lock_bar();
    let Some(bar) = bar.as_mut() else { return };
    change(bar);
    eprint!("{CLEAR_LINE}{}", bar.render());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bars_show_what_is_done() {
        let mut bar = Bar { title: "Building".to_string(), total: 5, ..Default::default() };
        assert_eq!(bar.render(), format!("\x1b[?7lBuilding [>{}] 0/5\x1b[?7h", " ".repeat(25)));
        bar.done = 2;
        bar.active = vec!["one".to_string(), "two (build script)".to_string()];
        let expected = format!("Building [{}>{}] 2/5: one, two (build script)", "=".repeat(10), " ".repeat(15));
        assert_eq!(bar.render(), format!("\x1b[?7l{expected}\x1b[?7h"));
        bar.done = 5;
        assert!(bar.render().contains(&format!("[{}>] 5/5", "=".repeat(25))));
    }

    #[test]
    fn durations_are_described_like_in_cargo() {
        assert_eq!(describe_duration(Duration::from_millis(254)), "0.25s");
        assert_eq!(describe_duration(Duration::from_secs(125)), "2m 05s");
    }
}
