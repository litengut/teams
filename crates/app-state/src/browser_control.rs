//! The session's managed sign-in browser, as `app-state` sees it (ADR 0031).
//!
//! `app-state` cannot depend on the `app` crate's Linux/macOS `linux_browser` module (that
//! would be a reverse dependency), so the session hands its browser in as this trait. Windows
//! (WebView2), `--endpoint` and the demo have none.

pub trait BrowserControl: Send + Sync {
    /// Stops the browser before a relaunch, so the next process does not race the old one for
    /// the same Chromium/Firefox profile lock.
    fn stop(&self);

    /// Shows the Microsoft sign-in window. `force` may open it again after the user closed it.
    fn open_login_window(&self, force: bool);

    /// Shows the sign-in window for a service with a token of its own, and keeps it open until
    /// Teams web can get that token: the chat token alone does not mean the service works.
    fn sign_in_for(&self, resource: &'static str);
}
