//! The window session: which view is open, how it got there, and whether the
//! page behind it is running at all.
//!
//! The window is created the first time something asks for a view and hidden
//! when closed. After sitting hidden for a while its web process is ended, which
//! gives back most of the web engine's memory, and the next open loads the page
//! again. So nothing that has to outlast that may live in the frontend: it asks
//! for this session when it starts and whenever it is told the session changed.
//!
//! The window itself is kept rather than destroyed. Destroying it does not
//! release the web view on Linux, so every reopening would leave another web
//! process behind.

use serde::{Deserialize, Serialize};
use std::sync::{Mutex, MutexGuard};
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, WebviewWindow, WebviewWindowBuilder, WindowEvent};

const LABEL: &str = "main";
const CHANGED: &str = "session-changed";

/// How long a hidden page is kept running, so that reopening it soon is instant.
const KEEP_RUNNING: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum View {
    Updates,
    Settings,
    About,
}

#[derive(Default)]
struct Session {
    /// `None` while closed.
    view: Option<View>,
    /// Where Settings and About go back to.
    previous: Option<View>,
    /// An update was launched from this window since it was opened. The only
    /// thing that may let "close the window after updating" act.
    update_launched: bool,
    /// Bumped on every open and close, so a timer can tell whether the window
    /// has been left alone since it was set.
    epoch: u64,
}

impl Session {
    fn open(&mut self, view: View) {
        self.epoch += 1;
        if self.view.is_none() {
            // A new session: an update launched before the window was last
            // closed must not close the one somebody just asked for.
            self.update_launched = false;
        }
        self.navigate(view);
    }

    fn navigate(&mut self, view: View) {
        if self.view != Some(view) {
            self.previous = self.view;
            self.view = Some(view);
        }
    }

    /// Settings and About return to where they were opened from. Everything
    /// else closes. Returns whether the window is still open.
    fn back(&mut self) -> bool {
        match (self.view, self.previous.take()) {
            (Some(View::Settings | View::About), Some(previous)) => {
                self.view = Some(previous);
                true
            }
            _ => {
                self.close();
                false
            }
        }
    }

    fn close(&mut self) {
        *self = Session {
            epoch: self.epoch + 1,
            ..Default::default()
        };
    }

    /// Whether a finished update may close the window: only one launched from
    /// it, and only while the user is still on that screen. Otherwise the close
    /// is dropped rather than deferred, because dismissing the window later
    /// would come out of nowhere.
    fn may_close_after_update(&self) -> bool {
        self.update_launched && self.view == Some(View::Updates)
    }

    fn left_alone_since(&self, epoch: u64) -> bool {
        self.view.is_none() && self.epoch == epoch
    }
}

#[derive(Default)]
pub struct WindowSession {
    session: Mutex<Session>,
    window: Mutex<WindowState>,
}

#[derive(Default)]
struct WindowState {
    page: Page,
    /// The window has been on screen before, so its place is the user's choice.
    shown_before: bool,
}

#[derive(Default, Clone, Copy, PartialEq)]
enum Page {
    /// On its way. Showing the window now would flash an empty frame.
    #[default]
    Loading,
    /// Loaded and laid out.
    Ready,
    /// Its web process was ended; it has to be loaded again.
    Asleep,
}

/// The session as the frontend sees it.
#[derive(Serialize)]
pub struct SessionView {
    view: Option<View>,
    /// First time open: the frontend centers it after sizing it.
    center: bool,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|e| e.into_inner())
}

fn session(app: &AppHandle) -> MutexGuard<'_, Session> {
    lock(&app.state::<WindowSession>().inner().session)
}

fn window_state(app: &AppHandle) -> MutexGuard<'_, WindowState> {
    lock(&app.state::<WindowSession>().inner().window)
}

pub fn current(app: &AppHandle) -> SessionView {
    SessionView {
        view: session(app).view,
        center: !window_state(app).shown_before,
    }
}

/// Open the window on a view, creating it the first time.
pub fn open(app: &AppHandle, view: View) {
    session(app).open(view);
    on_main_thread(app, present);
}

/// Move to another view inside the open window.
pub fn navigate(app: &AppHandle, view: View) {
    session(app).navigate(view);
    let _ = app.emit(CHANGED, ());
}

/// Leave the current view: back to the one before it, or closing the window.
pub fn back(app: &AppHandle) {
    let still_open = session(app).back();
    if still_open {
        let _ = app.emit(CHANGED, ());
    } else {
        put_away(app);
    }
}

pub fn close(app: &AppHandle) {
    session(app).close();
    put_away(app);
}

/// The page is laid out for the current view and can be shown.
pub fn ready(app: &AppHandle) {
    window_state(app).page = Page::Ready;
    on_main_thread(app, present);
}

/// An update was launched from the window.
pub fn update_launched(app: &AppHandle) {
    session(app).update_launched = true;
}

pub fn close_after_update(app: &AppHandle) {
    if session(app).may_close_after_update() {
        log::info!("Nothing left to update, closing the window");
        close(app);
    }
}

fn on_main_thread(app: &AppHandle, task: impl FnOnce(&AppHandle) + Send + 'static) {
    let handle = app.clone();
    if let Err(e) = app.run_on_main_thread(move || task(&handle)) {
        log::error!("Could not reach the main thread: {e}");
    }
}

/// Bring the window in line with an open session. Main thread only.
fn present(app: &AppHandle) {
    if session(app).view.is_none() {
        // Closed again meanwhile.
        return;
    }
    let Some(window) = app.get_webview_window(LABEL) else {
        if let Err(e) = create(app) {
            log::error!("Could not create the window: {e}");
        }
        return;
    };
    let page = window_state(app).page;
    match page {
        // The page calls `ready` when it gets there, which leads back here.
        Page::Loading => {}
        Page::Asleep => {
            window_state(app).page = Page::Loading;
            wake(&window);
        }
        Page::Ready => {
            window_state(app).shown_before = true;
            let _ = app.emit(CHANGED, ());
            let _ = window.show();
            let _ = window.set_focus();
        }
    }
}

fn create(app: &AppHandle) -> tauri::Result<()> {
    let config = &app.config().app.windows[0];
    let window = WebviewWindowBuilder::from_config(app, config)?.build()?;
    let app = app.clone();
    window.on_window_event(move |event| {
        // Closing only puts the window away; this is a tray app.
        if let WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            close(&app);
        }
    });
    Ok(())
}

fn put_away(app: &AppHandle) {
    let _ = app.emit(CHANGED, ());
    if let Some(window) = app.get_webview_window(LABEL) {
        let _ = window.hide();
    }

    let epoch = session(app).epoch;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(KEEP_RUNNING).await;
        on_main_thread(&app, move |app| {
            let Some(window) = app.get_webview_window(LABEL) else {
                return;
            };
            // A page still loading is left alone: it would report ready after
            // having been ended.
            if session(app).left_alone_since(epoch)
                && window_state(app).page == Page::Ready
                && put_to_sleep(&window)
            {
                window_state(app).page = Page::Asleep;
            }
        });
    });
}

/// End the page's web process. Returns whether that was possible.
#[cfg(target_os = "linux")]
fn put_to_sleep(window: &WebviewWindow) -> bool {
    use webkit2gtk::WebViewExt;
    window
        .with_webview(|webview| webview.inner().terminate_web_process())
        .is_ok()
}

#[cfg(not(target_os = "linux"))]
fn put_to_sleep(_window: &WebviewWindow) -> bool {
    false
}

fn wake(window: &WebviewWindow) {
    if let Err(e) = window.reload() {
        log::error!("Could not load the window's page again: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_goes_back_to_the_view_it_was_opened_from() {
        let mut session = Session::default();
        session.open(View::Updates);
        session.navigate(View::Settings);
        assert!(session.back());
        assert_eq!(session.view, Some(View::Updates));
        assert!(!session.back());
        assert_eq!(session.view, None);
    }

    #[test]
    fn settings_opened_from_the_tray_closes_the_window() {
        let mut session = Session::default();
        session.open(View::Settings);
        assert!(!session.back());
    }

    #[test]
    fn closing_forgets_where_the_user_was() {
        // Closed from the title bar on Updates, then Settings from the tray:
        // Cancel must close, not surface Updates.
        let mut session = Session::default();
        session.open(View::Updates);
        session.close();
        session.open(View::Settings);
        assert!(!session.back());
    }

    #[test]
    fn asking_for_the_open_view_again_changes_nothing() {
        let mut session = Session::default();
        session.open(View::Settings);
        session.open(View::Settings);
        assert!(!session.back());
    }

    #[test]
    fn an_update_closes_only_the_session_it_was_launched_from() {
        let mut session = Session::default();
        session.open(View::Updates);
        assert!(!session.may_close_after_update());
        session.update_launched = true;

        // Focusing the open window continues the session; Settings suspends it.
        session.open(View::Updates);
        assert!(session.may_close_after_update());
        session.navigate(View::Settings);
        assert!(!session.may_close_after_update());
        session.back();
        assert!(session.may_close_after_update());

        session.close();
        session.open(View::Updates);
        assert!(!session.may_close_after_update());
    }

    #[test]
    fn a_window_reopened_meanwhile_is_not_put_to_sleep() {
        let mut session = Session::default();
        session.open(View::Updates);
        session.close();
        let epoch = session.epoch;
        assert!(session.left_alone_since(epoch));
        session.open(View::Updates);
        assert!(!session.left_alone_since(epoch));
        session.close();
        assert!(!session.left_alone_since(epoch), "a later close has its own timer");
    }
}
