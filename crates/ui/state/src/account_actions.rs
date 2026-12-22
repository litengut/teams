//! Accounts and windows, as the views ask for them. The app crate holds the loaded accounts and
//! the windows, and answers these requests.

use std::sync::Arc;

use gpui_kit::{Context, WeakEntity};
use store::account::Account;

use crate::app_state::{AppEvent, AppState};
use crate::backend::{BackendEvent, ConnectionState};

/// Where an account opens.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OpenIn {
    /// The window that asks shows it in place of the account it showed.
    ThisWindow,
    NewWindow,
}

/// What a window's state asks for about accounts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountRequest {
    /// Show `account`, or a free place to sign in to one more when it is `None`.
    Open {
        account: Option<Account>,
        open_in: OpenIn,
    },
    /// Another window on the account and org this state shows.
    Duplicate,
    /// The account's session has to start again, e.g. on the path its email belongs to.
    Restart(Restart),
}

/// How the process starts again when the session cannot start over in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restart {
    pub reason: &'static str,
    /// An automatic switch keeps `--endpoint`.
    pub keep_endpoint: bool,
    /// The new session uses another cache than the one `--database` names.
    pub drop_database: bool,
}

impl AppState {
    /// The other accounts of this device, for the account menu.
    pub fn other_accounts(&self) -> Vec<app_base::accounts::KnownAccount> {
        if self.mode.demo {
            return crate::demo::other_accounts(&self.account);
        }
        app_base::accounts::others(&self.account)
    }

    /// Where a sign-in that is not finished can go back to.
    pub fn account_to_go_back_to(&self) -> Option<Account> {
        let known = self.other_accounts().into_iter().next()?;
        Some(known.account)
    }

    /// Chats with new messages in another account that is loaded.
    pub fn account_unread_count(&self, account: &Account) -> usize {
        self.account_unread
            .iter()
            .find(|(known, _)| known == account)
            .map_or(0, |(_, chats)| *chats)
    }

    pub fn open_account(
        &mut self,
        account: Option<Account>,
        open_in: OpenIn,
        cx: &mut Context<Self>,
    ) {
        cx.emit(AppEvent::Account(AccountRequest::Open { account, open_in }));
    }

    pub fn open_another_window(&mut self, cx: &mut Context<Self>) {
        cx.emit(AppEvent::Account(AccountRequest::Duplicate));
    }

    /// A state for another window on this one's account and org. It shares the cache, the sync
    /// and the sign-in, and has its own open chat, tab and drafts in progress.
    ///
    /// It gets the events of this state from [`AppState::add_mirror`] on, so what this state
    /// learned before has to be applied to it once: [`AppState::events_so_far`].
    pub fn mirror(&self) -> AppState {
        let mut mirror = AppState::new(self.store.clone(), self.mode);
        mirror.mirror = true;
        mirror.shown = false;
        mirror.account = self.account.clone();
        mirror.database = self.database.clone();
        mirror.orgs = self.orgs.clone();
        mirror.org_unread = self.org_unread.clone();
        mirror.org_sign_in = self.org_sign_in.clone();
        mirror.org_live_blocked = self.org_live_blocked.clone();
        mirror.gone_orgs = self.gone_orgs.clone();
        mirror.call_elsewhere = self.call_elsewhere;
        mirror.browser = self.browser.clone();
        mirror.recording_policy = self.recording_policy.clone();
        #[cfg(windows)]
        {
            mirror.task_dialog_host = self.task_dialog_host.clone();
        }
        if self.mode.demo {
            crate::demo::seed_directory(&mut mirror);
            mirror.own_email = self.own_email.clone();
            mirror.directory.me = self.directory.me.clone();
            mirror.directory.folders = self.directory.folders.clone();
        }
        mirror
    }

    /// The events that bring a mirror to where this state is.
    pub fn events_so_far(&self) -> Vec<BackendEvent> {
        let mut events = Vec::new();
        if self.connection != ConnectionState::Connecting {
            events.push(BackendEvent::Connection(self.connection.clone()));
        }
        events.push(BackendEvent::BrowserSignIn(self.browser_sign_in.clone()));
        events.push(BackendEvent::SignInHost(self.sign_in_host.clone()));
        events.push(BackendEvent::Live(self.live));
        events.extend(self.live_retry.clone().map(BackendEvent::LiveRetry));
        events.extend(self.calendar_nudge.clone().map(BackendEvent::CalendarNudge));
        events.extend(self.engine.clone().map(BackendEvent::Engine));
        let calls = self.call_launcher.clone().zip(self.live_session.clone());
        events.extend(calls.map(|(launcher, session)| BackendEvent::Calls(launcher, session)));
        let session = self.personal_session.clone();
        events.extend(session.map(BackendEvent::PersonalSession));
        if !self.calendar_events.is_empty() {
            events.push(BackendEvent::Calendar(self.calendar_events.clone()));
        }
        events.extend(
            self.last_sync
                .map(|at| BackendEvent::Synced { at, full: true }),
        );
        events
    }

    pub fn add_mirror(&mut self, mirror: WeakEntity<AppState>) {
        self.mirrors.retain(|known| known.upgrade().is_some());
        self.mirrors.push(mirror);
    }

    pub fn has_mirrors(&self) -> bool {
        !self.mirrors.is_empty()
    }

    /// Whether changes made here reach the account's other windows only through the store: there
    /// is no engine that tells every window about them.
    pub fn shares_changes_by_store(&self) -> bool {
        self.mode.demo || self.mode.context == crate::account_context::TeamsContext::Personal
    }

    /// Whether both show the same org of the same account, in two windows.
    pub fn same_place(&self, other: &AppState) -> bool {
        Arc::ptr_eq(&self.store, &other.store)
    }
}

impl BackendEvent {
    /// Whether the account's other windows need this event too. Rings, session changes and
    /// messages of watched orgs belong to the account and are handled once.
    pub fn is_for_mirrors(&self) -> bool {
        !matches!(
            self,
            BackendEvent::Ring(_)
                | BackendEvent::Opener(_)
                | BackendEvent::IncomingImages(_)
                | BackendEvent::GuestOrgRefused(_)
                | BackendEvent::OrgMessage(_)
                | BackendEvent::OrgGone(_)
                | BackendEvent::OrgSignIn { .. }
                | BackendEvent::OrgLiveBlocked { .. }
                | BackendEvent::CallPresence(_)
                | BackendEvent::SwitchToPersonal { .. }
                | BackendEvent::RetryWithoutOsSso
        )
    }
}
