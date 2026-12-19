//! The quick-download window (docs/development-plan.md §6.3): a small always-on-top window that
//! asks what to do with a download taken over from the browser. The request waits for the
//! answer, which goes back to the extension (start, later, let the browser do it, or drop it).

use std::sync::atomic::Ordering;

use omnidl_core::{ProbeInfo, TaskOptions};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager, WebviewUrl, WebviewWindowBuilder};
use tokio::sync::oneshot;

use crate::state::AppState;

/// What the window shows.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct QuickRequest {
    pub url: String,
    /// The browser's name for the file.
    pub file_name: Option<String>,
    pub size: Option<u64>,
    pub mime: Option<String>,
    /// The page's site ("this site" in "don't ask again").
    pub site: String,
    /// `chrome`, `edge`, `firefox`…
    pub browser: Option<String>,
    pub has_cookies: bool,
    pub has_referer: bool,
    pub save_dir: String,
    pub connections: u32,
    /// The request details, for probing the server as the browser would.
    pub options: TaskOptions,
    /// Where the link came from: the browser, the clipboard or the floating ball (the window
    /// words its title by it, and offers "let the browser download it" for the browser only).
    pub origin: Origin,
    /// What the server already said (the answer to a form, which is not sent again to ask):
    /// the window shows it instead of asking.
    pub probe: Option<ProbeInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    Browser,
    Clipboard,
    Float,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuickAction {
    Start,
    Later,
    Browser,
    Cancel,
}

/// The user's answer.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Decision {
    pub action: QuickAction,
    #[serde(default)]
    pub file_name: Option<String>,
    #[serde(default)]
    pub save_dir: Option<String>,
    #[serde(default)]
    pub connections: Option<u32>,
    #[serde(default)]
    pub speed_limit: Option<u64>,
    /// Don't ask again for this site.
    #[serde(default)]
    pub remember: bool,
    /// What the window learned from the server (name and size show at once in the list).
    #[serde(default)]
    pub probe: Option<ProbeInfo>,
}

impl Decision {
    fn just(action: QuickAction) -> Self {
        Self {
            action,
            file_name: None,
            save_dir: None,
            connections: None,
            speed_limit: None,
            remember: false,
            probe: None,
        }
    }
}

impl Decision {
    /// Puts what the user chose (start or later) into `task`. `connections` is the global
    /// default: the same number is not stored on the task.
    pub fn apply(self, task: &mut omnidl_core::NewTask, connections: u32) {
        task.start = self.action == QuickAction::Start;
        if let Some(n) = self.file_name.filter(|n| !n.trim().is_empty()) {
            task.options.file_name = Some(omnidl_core::filename::sanitize(&n));
        }
        if let Some(dir) = self.save_dir.filter(|d| !d.trim().is_empty()) {
            task.save_dir = dir;
        }
        task.options.connections = self.connections.filter(|&c| c != connections);
        task.options.speed_limit = self.speed_limit.filter(|&l| l > 0);
        task.probe = self.probe;
    }
}

pub struct Pending {
    pub request: QuickRequest,
    reply: Option<oneshot::Sender<Decision>>,
}

/// Opens a window for `request` and waits for the answer. Closing the window cancels; a window
/// that cannot be opened starts the download (better than losing it).
pub async fn ask(app: &AppHandle, request: QuickRequest) -> Decision {
    let state = app.state::<AppState>();
    let label = format!("quick-{}", state.quick_seq.fetch_add(1, Ordering::SeqCst));
    let (tx, rx) = oneshot::channel();
    state
        .quick
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .insert(
            label.clone(),
            Pending {
                request,
                reply: Some(tx),
            },
        );
    if let Err(e) = open_window(app, &label) {
        tracing::error!("quick-download window: {e}");
        state
            .quick
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&label);
        return Decision::just(QuickAction::Start);
    }
    rx.await
        .unwrap_or_else(|_| Decision::just(QuickAction::Cancel))
}

/// Delivers the answer for the window `label` (once).
pub fn resolve(state: &AppState, label: &str, decision: Decision) {
    let pending = state
        .quick
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(label);
    if let Some(mut p) = pending
        && let Some(tx) = p.reply.take()
    {
        let _ = tx.send(decision);
    }
}

/// The window closed without an answer.
pub fn closed(state: &AppState, label: &str) {
    resolve(state, label, Decision::just(QuickAction::Cancel));
}

/// The window's width; its height follows what the page shows (`fit`).
const WIDTH: f64 = 560.0;
/// The usual height ("Advanced" closed).
const HEIGHT: f64 = 244.0;
/// Heights the page may ask for.
const MIN_HEIGHT: f64 = 160.0;
const MAX_HEIGHT: f64 = 900.0;

/// Hidden until the page has drawn (it shows and focuses itself), its own title bar. The page
/// sets its height to what it shows ("Advanced" open or not, the language); this is the usual one.
///
/// The size is pinned with a minimum and maximum, as the floating ball's is: without them GTK
/// limits a window that cannot be resized to the web view's natural size, which WebKitGTK gives
/// as the size of the page's contents. Page and window then grow each other (KDE with display
/// scaling: a window far larger than its contents).
fn open_window(app: &AppHandle, label: &str) -> tauri::Result<()> {
    let settings = app.state::<AppState>().settings();
    let b = WebviewWindowBuilder::new(app, label, WebviewUrl::App("index.html".into()))
        .title("Omni Download")
        .inner_size(WIDTH, HEIGHT)
        .min_inner_size(WIDTH, HEIGHT)
        .max_inner_size(WIDTH, HEIGHT)
        .resizable(false)
        .maximizable(false)
        .minimizable(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .decorations(false)
        .center()
        .visible(false);
    let w = crate::material::prepare(crate::with_devtools(b), &settings).build()?;
    crate::window_icons(&w.as_ref().window());
    Ok(())
}

/// The height the page needs, in logical pixels, within what a quick window may be.
pub fn fit_height(height: f64) -> f64 {
    if height.is_finite() {
        height.round().clamp(MIN_HEIGHT, MAX_HEIGHT)
    } else {
        HEIGHT
    }
}

/// Sets the window to `height` (its width stays), moving its minimum and maximum with it.
pub fn fit(window: &tauri::WebviewWindow, height: f64) -> tauri::Result<()> {
    use tauri::LogicalSize;
    let next = LogicalSize::new(WIDTH, fit_height(height));
    let now = window
        .inner_size()?
        .to_logical::<f64>(window.scale_factor()?)
        .height;
    // Growing: the maximum first; shrinking: the minimum first (the limits never cross).
    if next.height >= now {
        window.set_max_size(Some(next))?;
        window.set_min_size(Some(next))?;
    } else {
        window.set_min_size(Some(next))?;
        window.set_max_size(Some(next))?;
    }
    window.set_size(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_height_within_bounds() {
        assert_eq!(fit_height(300.4), 300.0);
        assert_eq!(fit_height(10.0), MIN_HEIGHT);
        assert_eq!(fit_height(5000.0), MAX_HEIGHT);
        assert_eq!(fit_height(f64::NAN), HEIGHT);
    }
}
