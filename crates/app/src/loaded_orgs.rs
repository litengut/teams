//! The accounts and orgs loaded in the app, and the windows that show them. Each account has its
//! home org's state and every guest org opened so far. The main window shows one of these states;
//! switching shows another one's views in place, and the rest keep syncing behind it and stay
//! loaded until the app quits (ADR 0041, ADR 0062).
//!
//! Every further window shows mirrors: states of its own on the cache and sync of a loaded one,
//! so two windows can show different accounts, or two chats of the same account.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use app_base::orgs::Org;
use gpui_kit::*;
use store::Store;
use store::account::Account;

use crate::account_actions::{AccountRequest, OpenIn, Restart};
use crate::account_opener::{AccountOpener, OpenedAccount, Prepared, PreparedSession};
use crate::account_session::{self, SessionEvents};
use crate::app_state::{AppEvent, AppHandle, AppState, Mode};
use crate::backend::OpenOrg;
use crate::call::actions::merge_endpoint_presence;
use crate::org_actions::OrgRequest;
use crate::views::shell::{AppShell, OpenTarget, Startup};
use app_ui_kit::leaving::{Leaving, LeavingLayers};

/// The account the main window showed last, for the next start. Empty for the default account.
const SHOWN_ACCOUNT_KEY: &str = "shown_account";
/// The other accounts load once the first one is on screen.
const LOAD_OTHERS_DELAY: Duration = Duration::from_millis(1500);
/// The views of a loaded account are built ahead of the first switch to it, when the window has
/// settled.
const BUILD_AHEAD_DELAY: Duration = Duration::from_millis(400);
/// Long enough to soften a switch, short enough not to be waited for.
const SWITCH_FADE: Duration = Duration::from_millis(140);
/// The old views stay until the new ones have drawn this often: some parts are measured in one
/// frame and placed in the next.
const SETTLE_FRAMES: u32 = 2;
/// A chat that loads for longer than this shows its loading state.
const SETTLE_LIMIT: Duration = Duration::from_millis(350);
/// Views built ahead draw once, covered by the shown ones, so their pictures and texts are loaded.
const WARM_UP: Duration = Duration::from_millis(600);

/// What a guest org's state needs from the session that opened the home org.
pub struct GuestSetup {
    pub account: Account,
    pub mode: Mode,
    /// Guest caches sit beside the home cache the `--database` flag names.
    pub database: Option<PathBuf>,
    pub start_org: Option<Org>,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub browser: Option<crate::linux_browser::BrowserHost>,
    #[cfg(windows)]
    pub task_dialog_host: Option<Arc<webview::WebViewTransport>>,
}

impl GuestSetup {
    fn open_state(&self, org: &Org, home: &Entity<AppState>, cx: &mut App) -> Entity<AppState> {
        let home = home.read(cx);
        let mut orgs = home.orgs.clone();
        let (org_unread, org_sign_in) = (home.org_unread.clone(), home.org_sign_in.clone());
        let org_live_blocked = home.org_live_blocked.clone();
        let home_store = home.store.clone();
        orgs.activate(org);
        let store = if self.mode.demo {
            let store = Store::open_in_memory().expect("in-memory store");
            crate::demo::seed_guest(&store, org);
            store
        } else {
            let file = orgs.database_file();
            let path = match self.database.as_deref().and_then(std::path::Path::parent) {
                Some(folder) => folder.join(file),
                None => account_session::data_path(&self.account, &file),
            };
            account_session::open_store(&path)
        };
        store.take_app_settings_from(home_store);
        cx.new(|_| {
            let mut state = AppState::new(Arc::new(store), self.mode);
            state.account = self.account.clone();
            state.database = self.database.clone();
            state.orgs = orgs;
            state.org_unread = org_unread;
            state.org_sign_in = org_sign_in;
            state.org_live_blocked = org_live_blocked;
            state.shown = false;
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                state.browser = self.browser.clone().map(|browser| {
                    Arc::new(browser) as Arc<dyn crate::browser_control::BrowserControl>
                });
            }
            #[cfg(windows)]
            {
                state.browser = self
                    .task_dialog_host
                    .clone()
                    .map(crate::webview_sign_in::WebViewSignIn::control);
                state.task_dialog_host = self.task_dialog_host.clone();
            }
            state
        })
    }
}

struct Guest {
    org: Org,
    state: Entity<AppState>,
    _subscription: Subscription,
    /// Its sync; empty until the home org signed in, and in the demo.
    open: Option<OpenOrg>,
}

/// How often a guest org that removed the account is checked for the end of its call.
const GONE_POLL: Duration = Duration::from_secs(1);

/// One account's states.
struct LoadedAccount {
    setup: GuestSetup,
    home: Entity<AppState>,
    guests: Vec<Guest>,
    /// The org the account shows when a window switches to it.
    current: Entity<AppState>,
    /// The guest org it showed in the last run, until the account is shown for the first time.
    start_org: Option<Org>,
    /// Guest orgs that removed the account while they held a call: they close when it ends.
    gone_after_call: HashSet<String>,
    _subscription: Subscription,
}

impl LoadedAccount {
    fn states(&self) -> impl Iterator<Item = &Entity<AppState>> {
        std::iter::once(&self.home).chain(self.guests.iter().map(|guest| &guest.state))
    }
}

/// A window beside the main one.
struct ExtraWindow {
    id: u64,
    handle: Option<AnyWindowHandle>,
    shown: Entity<AppState>,
    mirrors: Vec<Mirror>,
}

struct Mirror {
    source: Entity<AppState>,
    state: Entity<AppState>,
    _subscription: Subscription,
}

/// The windows that show accounts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowKey {
    Main,
    Extra(u64),
}

/// What happens with an account once it is loaded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Place {
    Window(WindowKey),
    NewWindow,
    /// It only syncs, and its views are made ready.
    Background,
}

pub struct LoadedOrgs {
    /// The account the app started with comes first and stays: the settings live in its cache.
    accounts: Vec<LoadedAccount>,
    shown: Entity<AppState>,
    extras: Vec<ExtraWindow>,
    next_extra: u64,
    /// The window the user was in last. Badge, tray and links follow it.
    front: WindowKey,
    /// States of closed windows that still hold the call.
    lingering: Vec<Mirror>,
    /// Accounts on their way, and what happens with each once it is there.
    opening: Vec<(Account, Vec<Place>)>,
    opener: Option<Arc<AccountOpener>>,
    /// Message events sent on to another window, so they are not sent back.
    relayed: HashMap<EntityId, usize>,
}

pub enum LoadedOrgsEvent {
    /// The window shows another state, or should open `open` in the one it shows.
    Shown {
        window: WindowKey,
        open: Option<OpenTarget>,
    },
    /// The state is loaded and not shown: its views can be built ahead.
    Ready(Entity<AppState>),
    /// The state was stopped; its views go.
    Closed(Entity<AppState>),
}

impl EventEmitter<LoadedOrgsEvent> for LoadedOrgs {}

struct LoadedOrgsHandle(Entity<LoadedOrgs>);

impl Global for LoadedOrgsHandle {}

/// What every loaded state needs from the crates above it.
fn attach(state: &Entity<AppState>, cx: &mut App) {
    // The mailbox settings it reads also set the date format, so it does not wait for its tab.
    app_calendar_state::calendar(state, cx);
    crate::agent_api::watch(state, cx);
}

/// Holds the first account's home org and shows the guest org the window showed last time, if any.
pub fn install(home: Entity<AppState>, setup: GuestSetup, cx: &mut App) -> Entity<LoadedOrgs> {
    attach(&home, cx);
    let start = setup.start_org.clone();
    let orgs = cx.new(|cx| LoadedOrgs {
        accounts: vec![LoadedAccount {
            _subscription: cx.subscribe(&home, LoadedOrgs::on_state_event),
            setup,
            home: home.clone(),
            guests: Vec::new(),
            current: home.clone(),
            start_org: None,
            gone_after_call: HashSet::new(),
        }],
        shown: home,
        extras: Vec::new(),
        next_extra: 0,
        front: WindowKey::Main,
        lingering: Vec::new(),
        opening: Vec::new(),
        opener: None,
        relayed: HashMap::new(),
    });
    cx.set_global(LoadedOrgsHandle(orgs.clone()));
    if let Some(org) = start {
        orgs.update(cx, |orgs, cx| {
            let target = orgs.org_state(0, &org, cx);
            orgs.show_state(target, None, cx)
        });
    }
    orgs
}

/// The loaded org that holds the call, if one does.
pub fn call_holder(cx: &App) -> Option<Entity<AppState>> {
    handle(cx)?
        .read(cx)
        .states()
        .into_iter()
        .find(|state| state.read(cx).call.is_some())
}

/// Whether any loaded org has a call, also one on hold or still connecting.
pub fn any_in_call(cx: &App) -> bool {
    handle(cx).is_some_and(|orgs| {
        orgs.read(cx)
            .states()
            .iter()
            .any(|state| state.read(cx).in_call())
    })
}

/// The org a quit or a sign-out asks about: the one that holds the call, else the shown one.
pub fn call_or_shown(cx: &App) -> Option<Entity<AppState>> {
    call_holder(cx).or_else(|| Some(handle(cx)?.read(cx).front_state().clone()))
}

pub fn handle(cx: &App) -> Option<Entity<LoadedOrgs>> {
    cx.try_global::<LoadedOrgsHandle>()
        .map(|handle| handle.0.clone())
}

/// Call from `on_window_closed`. Whether `window` was one beside the main window.
pub fn note_closed(window: WindowId, cx: &mut App) -> bool {
    handle(cx).is_some_and(|orgs| orgs.update(cx, |orgs, cx| orgs.close_extra(window, cx)))
}

pub fn has_extra_windows(cx: &App) -> bool {
    handle(cx).is_some_and(|orgs| !orgs.read(cx).extras.is_empty())
}

/// Whether closing the front window beside the main one ends the app: the main window is closed
/// already, and not into the tray.
pub fn is_last_window(cx: &App) -> bool {
    crate::main_window::quits_with_last_window(cx)
        && handle(cx).is_some_and(|orgs| orgs.read(cx).extras.len() <= 1)
}

/// The window that shows `state`. A further window's state whose window is closed goes back to the
/// main one; `None` when the main window shows something else.
pub fn window_showing(state: &Entity<AppState>, cx: &App) -> Option<AnyWindowHandle> {
    if let Some(window) = extra_window_of(state, cx) {
        return Some(window);
    }
    let shown = handle(cx).is_none_or(|orgs| orgs.read(cx).shown() == state);
    (shown || state.read(cx).mirror)
        .then(|| crate::main_window::current(cx))
        .flatten()
}

/// The window beside the main one that shows `state`.
pub fn extra_window_of(state: &Entity<AppState>, cx: &App) -> Option<AnyWindowHandle> {
    let orgs = handle(cx)?;
    let orgs = orgs.read(cx);
    let extra = orgs
        .extras
        .iter()
        .find(|extra| extra.mirrors.iter().any(|mirror| mirror.state == *state))?;
    extra.handle
}

impl LoadedOrgs {
    /// The state the main window shows.
    pub fn shown(&self) -> &Entity<AppState> {
        &self.shown
    }

    pub fn shown_in(&self, window: WindowKey) -> &Entity<AppState> {
        match window {
            WindowKey::Main => &self.shown,
            WindowKey::Extra(id) => self
                .extras
                .iter()
                .find(|extra| extra.id == id)
                .map_or(&self.shown, |extra| &extra.shown),
        }
    }

    pub fn front_state(&self) -> &Entity<AppState> {
        self.shown_in(self.front)
    }

    /// The home org's state of every account, the first account first. Rings and meeting
    /// reminders come from these.
    pub fn homes(&self) -> Vec<Entity<AppState>> {
        self.accounts
            .iter()
            .map(|account| account.home.clone())
            .collect()
    }

    /// The states that sync: per account the home org first, then the guest orgs in the order
    /// they were opened.
    pub fn synced_states(&self) -> Vec<Entity<AppState>> {
        self.accounts
            .iter()
            .flat_map(LoadedAccount::states)
            .cloned()
            .collect()
    }

    /// Every state, also the ones of further windows.
    pub fn states(&self) -> Vec<Entity<AppState>> {
        let mirrors = self
            .mirrors()
            .map(|mirror| mirror.state.clone())
            .collect::<Vec<_>>();
        self.synced_states().into_iter().chain(mirrors).collect()
    }

    fn mirrors(&self) -> impl Iterator<Item = &Mirror> {
        self.extras
            .iter()
            .flat_map(|extra| &extra.mirrors)
            .chain(&self.lingering)
    }

    /// The loaded state behind `state`: itself, or the one a further window's state mirrors.
    pub fn source_of(&self, state: &Entity<AppState>) -> Entity<AppState> {
        self.mirrors()
            .find(|mirror| mirror.state == *state)
            .map_or_else(|| state.clone(), |mirror| mirror.source.clone())
    }

    fn account_of(&self, state: &Entity<AppState>) -> Option<usize> {
        let source = self.source_of(state);
        self.accounts
            .iter()
            .position(|account| account.states().any(|known| *known == source))
    }

    /// The states of one account, also the ones of further windows.
    fn account_states(&self, index: usize) -> Vec<Entity<AppState>> {
        let own: Vec<_> = self.accounts[index].states().cloned().collect();
        let mirrors: Vec<_> = self
            .mirrors()
            .filter(|mirror| own.contains(&mirror.source))
            .map(|mirror| mirror.state.clone())
            .collect();
        own.into_iter().chain(mirrors).collect()
    }

    fn window_of(&self, state: &Entity<AppState>) -> WindowKey {
        self.extras
            .iter()
            .find(|extra| extra.mirrors.iter().any(|mirror| mirror.state == *state))
            .map_or(WindowKey::Main, |extra| WindowKey::Extra(extra.id))
    }

    fn on_state_event(
        &mut self,
        state: Entity<AppState>,
        event: &AppEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(index) = self.account_of(&state) else {
            return;
        };
        match event {
            AppEvent::Org(OrgRequest::Show {
                org,
                open_conversation,
            }) => {
                let target = self.org_state(index, org, cx);
                // A chat of a guest org that is no longer listed (a notification from before) is
                // not looked up in the home org.
                let open = open_conversation
                    .clone()
                    .filter(|_| !org.guest || target != self.accounts[index].home)
                    .map(OpenTarget::Conversation);
                self.show_in(self.window_of(&state), target, open, cx);
            }
            AppEvent::Org(OrgRequest::Reveal(conversation_id)) => {
                let source = self.source_of(&state);
                let window = if self.source_of(&self.front_state().clone()) == source {
                    self.front
                } else {
                    WindowKey::Main
                };
                if window == WindowKey::Main && crate::main_window::is_hidden(cx) {
                    // No views are there to open the conversation: the new window finds it open.
                    let selection =
                        crate::app_state::selection_for(&source.read(cx).sidebar, conversation_id);
                    if let Some(selection) = selection {
                        source.update(cx, |state, cx| state.select(selection, cx));
                    }
                }
                let open = Some(OpenTarget::Conversation(conversation_id.clone()));
                self.show_in(window, source, open, cx);
                self.raise(window, cx);
            }
            AppEvent::Org(OrgRequest::Refused(tenant_id)) => {
                self.leave_refused(index, tenant_id, cx)
            }
            AppEvent::Org(OrgRequest::Gone(tenant_id)) => self.leave_gone(index, tenant_id, cx),
            AppEvent::Org(OrgRequest::HangUpElsewhere) => {
                for other in self.states().into_iter().filter(|other| *other != state) {
                    other.update(cx, |state, cx| {
                        if state.call.is_some() {
                            state.leave_call(cx);
                        }
                    });
                }
            }
            AppEvent::Account(AccountRequest::Open { account, open_in }) => {
                let place = match open_in {
                    OpenIn::ThisWindow => Place::Window(self.window_of(&state)),
                    OpenIn::NewWindow => Place::NewWindow,
                };
                if account.is_none() && state.read(cx).mode.demo {
                    return;
                }
                let account = account
                    .clone()
                    .unwrap_or_else(|| app_base::accounts::unused(&state.read(cx).account));
                self.open_account(account, place, cx);
            }
            AppEvent::Account(AccountRequest::Duplicate) => {
                let source = self.source_of(&state);
                self.open_window(source, cx);
            }
            AppEvent::Account(AccountRequest::Restart(restart)) => {
                self.restart(index, *restart, cx)
            }
            AppEvent::Status | AppEvent::OrgMessage(_) if state == self.accounts[index].home => {
                self.share_account_orgs(index, cx);
                self.start_waiting(index, cx);
            }
            AppEvent::Sidebar => {
                self.share_unread(index, &state, cx);
                if state == self.accounts[index].home {
                    self.share_account_unread(cx);
                }
                self.share_sidebar(&state, cx);
            }
            AppEvent::Messages(conversation_id) => self.share_messages(&state, conversation_id, cx),
            AppEvent::Call => self.follow_call(cx),
            _ => {}
        }
    }

    /// The state of `org` in the account, loaded if it is not yet.
    fn org_state(&mut self, index: usize, org: &Org, cx: &mut Context<Self>) -> Entity<AppState> {
        let account = &self.accounts[index];
        let mut orgs = account.home.read(cx).orgs.clone();
        orgs.activate(org);
        // An org that is not a guest tenant (any more) is the home org: never its cache twice.
        if orgs.active_guest().is_none() {
            account.home.clone()
        } else if let Some(guest) = account.guests.iter().find(|guest| guest.org.id == org.id) {
            guest.state.clone()
        } else {
            self.open_guest(index, org, cx)
        }
    }

    /// The state an account shows: the org it showed last.
    fn current_state(&mut self, index: usize, cx: &mut Context<Self>) -> Entity<AppState> {
        match self.accounts[index].start_org.take() {
            Some(org) => self.org_state(index, &org, cx),
            None => self.accounts[index].current.clone(),
        }
    }

    /// Shows `source`, a state that syncs, in `window`.
    fn show_in(
        &mut self,
        window: WindowKey,
        source: Entity<AppState>,
        open: Option<OpenTarget>,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.account_of(&source) {
            self.accounts[index].current = source.clone();
        }
        let WindowKey::Extra(id) = window else {
            self.show_state(source, open, cx);
            return;
        };
        let known = self
            .extras
            .iter()
            .find(|extra| extra.id == id)
            .map(|extra| {
                extra
                    .mirrors
                    .iter()
                    .find(|mirror| mirror.source == source)
                    .map(|mirror| mirror.state.clone())
            });
        let target = match known {
            None => return,
            Some(Some(mirror)) => mirror,
            Some(None) => {
                let mirror = Self::mirror(&source, cx);
                let state = mirror.state.clone();
                if let Some(extra) = self.extras.iter_mut().find(|extra| extra.id == id) {
                    extra.mirrors.push(mirror);
                }
                state
            }
        };
        if let Some(extra) = self.extras.iter_mut().find(|extra| extra.id == id)
            && extra.shown != target
        {
            let previous = std::mem::replace(&mut extra.shown, target.clone());
            Self::swap_shown(&previous, &target, cx);
        }
        self.shown_changed(window, open, cx);
    }

    fn show_state(
        &mut self,
        target: Entity<AppState>,
        open: Option<OpenTarget>,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.account_of(&target) {
            self.accounts[index].current = target.clone();
        }
        if target != self.shown {
            let previous = std::mem::replace(&mut self.shown, target.clone());
            Self::swap_shown(&previous, &target, cx);
            let state = target.read(cx);
            if !state.mode.demo {
                let name = state.account.name().unwrap_or_default();
                let _ = state.store.set_meta(SHOWN_ACCOUNT_KEY, name);
            }
        }
        self.shown_changed(WindowKey::Main, open, cx);
    }

    /// A window shows the account of `state`: its sign-in may open a window.
    fn bring_forward(&self, state: &Entity<AppState>) {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(index) = self.account_of(state)
            && let Some(browser) = &self.accounts[index].setup.browser
        {
            browser.bring_forward();
        }
        #[cfg(windows)]
        let _ = state;
    }

    fn swap_shown(previous: &Entity<AppState>, target: &Entity<AppState>, cx: &mut Context<Self>) {
        previous.update(cx, |state, cx| {
            state.set_shown(false);
            cx.notify();
        });
        target.update(cx, |state, cx| {
            state.set_shown(true);
            cx.emit(AppEvent::Status);
            cx.notify();
        });
    }

    fn shown_changed(
        &mut self,
        window: WindowKey,
        open: Option<OpenTarget>,
        cx: &mut Context<Self>,
    ) {
        self.bring_forward(self.shown_in(window));
        self.front = window;
        self.follow_front(cx);
        self.follow_call(cx);
        cx.emit(LoadedOrgsEvent::Shown { window, open });
        cx.notify();
    }

    /// The user went to `window`.
    pub fn activate(&mut self, window: WindowKey, cx: &mut Context<Self>) {
        if self.front != window {
            self.front = window;
            self.follow_front(cx);
        }
    }

    fn follow_front(&self, cx: &mut Context<Self>) {
        let state = self.front_state().clone();
        let window = self.handle_of(self.front);
        cx.set_global(AppHandle(state.clone()));
        if let Some(center) = crate::views::shell::notification_center(cx) {
            center.update(cx, |center, cx| center.show(&state, window, cx));
        }
    }

    /// The window beside the main one; `None` for the main window, which may be closed.
    fn handle_of(&self, window: WindowKey) -> Option<AnyWindowHandle> {
        let WindowKey::Extra(id) = window else {
            return None;
        };
        let extra = self.extras.iter().find(|extra| extra.id == id)?;
        extra.handle
    }

    fn raise(&self, window: WindowKey, cx: &mut Context<Self>) {
        let handle = self.handle_of(window);
        cx.defer(move |cx| match handle {
            Some(handle) => {
                handle
                    .update(cx, |_, window, _| window.activate_window())
                    .ok();
                cx.activate(true);
            }
            None => crate::main_window::show(cx),
        });
    }

    fn open_guest(&mut self, index: usize, org: &Org, cx: &mut Context<Self>) -> Entity<AppState> {
        let home = self.accounts[index].home.clone();
        // Its own sync tells again when it needs a sign-in.
        home.update(cx, |state, _| {
            state.org_sign_in.remove(&org.id);
            state.org_live_blocked.remove(&org.id);
        });
        let setup = &self.accounts[index].setup;
        let state = setup.open_state(org, &home, cx);
        let demo = setup.mode.demo;
        attach(&state, cx);
        if demo {
            crate::demo::start_guest_session(&state, cx);
        }
        self.watch(&state, cx);
        self.accounts[index].guests.push(Guest {
            org: org.clone(),
            state: state.clone(),
            _subscription: cx.subscribe(&state, Self::on_state_event),
            open: None,
        });
        self.share_account_orgs(index, cx);
        self.start_waiting(index, cx);
        self.share_unread(index, &home, cx);
        self.share_unread(index, &state, cx);
        self.follow_call(cx);
        state
    }

    fn watch(&self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        if let Some(center) = crate::views::shell::notification_center(cx) {
            center.update(cx, |center, cx| center.watch_org(state, cx));
        }
    }

    /// Starts the sync of every guest org opened before the home org signed in.
    fn start_waiting(&mut self, index: usize, cx: &mut Context<Self>) {
        let account = &mut self.accounts[index];
        if account.setup.mode.demo {
            return;
        }
        let Some(opener) = account.home.read(cx).org_opener.clone() else {
            return;
        };
        for guest in account
            .guests
            .iter_mut()
            .filter(|guest| guest.open.is_none())
        {
            let store = guest.state.read(cx).store.clone();
            let mut open = opener.open(&guest.org, store);
            if let Some(events) = SessionEvents::new(
                open.events.take(),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                account.setup.browser.clone(),
                #[cfg(windows)]
                account
                    .setup
                    .task_dialog_host
                    .clone()
                    .map(crate::webview_sign_in::WebViewSignIn::control),
            ) {
                events.forward(guest.state.clone(), cx);
            }
            guest.open = Some(open);
        }
    }

    /// One call at a time across orgs, accounts and windows: the others refuse a second one, and
    /// the call windows and call sounds follow the state that holds the call.
    pub(crate) fn follow_call(&mut self, cx: &mut Context<Self>) {
        // Kept only for its call.
        self.lingering
            .retain(|mirror| mirror.state.read(cx).call.is_some());
        let states = self.states();
        let holder = states
            .iter()
            .find(|state| state.read(cx).call.is_some())
            .cloned();
        for state in &states {
            let elsewhere = holder.as_ref().is_some_and(|holder| holder != state);
            state.update(cx, |state, _| state.call_elsewhere = elsewhere);
        }
        let shown_account = self.account_of(&self.shown).unwrap_or_default();
        let target = holder.unwrap_or_else(|| self.accounts[shown_account].home.clone());
        // A call in a further window counts for the org it belongs to.
        for state in self.synced_states() {
            let mirrored = self
                .mirrors()
                .filter(|mirror| mirror.source == state)
                .map(|mirror| mirror.state.read(cx).current_call_presence())
                .reduce(merge_endpoint_presence)
                .unwrap_or_default();
            state.update(cx, |state, _| state.set_mirrored_call_presence(mirrored));
        }
        if let Some(center) = crate::views::shell::notification_center(cx) {
            center.update(cx, |center, cx| center.follow_call(&target, cx));
        }
        if let Some(windows) = crate::views::shell::call_windows(cx) {
            windows.update(cx, |windows, _| windows.follow(&target));
        }
        // Deferred: it reads the loaded orgs, which are being updated here.
        #[cfg(target_os = "macos")]
        cx.defer(move |cx| crate::mac_terminate::note_calls(&target, cx));
    }

    /// A call, or a call report still waiting for the engine's diagnostics, as on sign-out.
    fn guest_busy(&self, index: usize, tenant_id: &str, cx: &App) -> bool {
        let mut guests = self.accounts[index].guests.iter();
        let Some(guest) = guests.find(|guest| guest.org.id == tenant_id) else {
            return false;
        };
        let mirrors = self.mirrors().filter(|mirror| mirror.source == guest.state);
        std::iter::once(&guest.state)
            .chain(mirrors.map(|mirror| &mirror.state))
            .any(|state| {
                let state = state.read(cx);
                state.in_call() || state.call_reports_awaiting_diagnostics()
            })
    }

    /// Microsoft refused the guest org's sign-in: back to the home org, and the guest org stops.
    fn leave_refused(&mut self, index: usize, tenant_id: &str, cx: &mut Context<Self>) {
        // A guest that removed the account closes on its own once its call report is done.
        if self.accounts[index].gone_after_call.contains(tenant_id)
            || !self.close_guest(index, tenant_id, cx)
        {
            return;
        }
        self.accounts[index]
            .home
            .clone()
            .update(cx, |state, cx| state.announce_refused_org(tenant_id, cx));
        self.share_account_orgs(index, cx);
    }

    /// The guest org removed the account: close it if it is loaded, then drop it everywhere. A
    /// guest in a call stays until the call and its report are done.
    fn leave_gone(&mut self, index: usize, tenant_id: &str, cx: &mut Context<Self>) {
        if self.guest_busy(index, tenant_id, cx) {
            if self.accounts[index]
                .gone_after_call
                .insert(tenant_id.to_owned())
            {
                let tenant_id = tenant_id.to_owned();
                cx.spawn(async move |this, cx| {
                    loop {
                        cx.background_executor().timer(GONE_POLL).await;
                        let Ok(busy) =
                            this.update(cx, |orgs, cx| orgs.guest_busy(index, &tenant_id, cx))
                        else {
                            return;
                        };
                        if !busy {
                            let _ =
                                this.update(cx, |orgs, cx| orgs.leave_gone(index, &tenant_id, cx));
                            return;
                        }
                    }
                })
                .detach();
            }
            return;
        }
        self.accounts[index].gone_after_call.remove(tenant_id);
        self.close_guest(index, tenant_id, cx);
        self.accounts[index]
            .home
            .clone()
            .update(cx, |state, cx| state.drop_gone_org(tenant_id, cx));
        self.share_account_orgs(index, cx);
    }

    /// Stops a loaded guest org and shows the home org if it was shown. False when not loaded.
    fn close_guest(&mut self, index: usize, tenant_id: &str, cx: &mut Context<Self>) -> bool {
        let Some(position) = self.accounts[index]
            .guests
            .iter()
            .position(|guest| guest.org.id == tenant_id)
        else {
            return false;
        };
        let home = self.accounts[index].home.clone();
        let guest = self.accounts[index].guests.remove(position);
        guest
            .state
            .update(cx, |state, _| state.clear_call_presence());
        self.replace_state(&guest.state, &home, cx);
        for state in self.account_states(index) {
            state.update(cx, |state, _| {
                state.org_unread.remove(tenant_id);
            });
        }
        self.follow_call(cx);
        true
    }

    /// `gone` was stopped: the windows that show it show `instead`, and its views go.
    fn replace_state(
        &mut self,
        gone: &Entity<AppState>,
        instead: &Entity<AppState>,
        cx: &mut Context<Self>,
    ) {
        for account in &mut self.accounts {
            if account.current == *gone {
                account.current = instead.clone();
            }
        }
        if self.shown == *gone {
            self.show_state(instead.clone(), None, cx);
        }
        let mirrored: Vec<(u64, Entity<AppState>, bool)> = self
            .extras
            .iter()
            .flat_map(|extra| {
                let mirrors = extra.mirrors.iter().filter(|mirror| mirror.source == *gone);
                mirrors.map(|mirror| {
                    let state = mirror.state.clone();
                    (extra.id, state.clone(), extra.shown == state)
                })
            })
            .collect();
        for (id, state, shown) in mirrored {
            if shown {
                self.show_in(WindowKey::Extra(id), instead.clone(), None, cx);
            }
            if let Some(extra) = self.extras.iter_mut().find(|extra| extra.id == id) {
                extra.mirrors.retain(|mirror| mirror.state != state);
            }
            self.close_state(&state, cx);
        }
        self.close_state(gone, cx);
    }

    fn close_state(&mut self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        if let Some(center) = crate::views::shell::notification_center(cx) {
            center.update(cx, |center, _| center.forget_org(state));
        }
        cx.emit(LoadedOrgsEvent::Closed(state.clone()));
        crate::views::shell::forget_org_parts(state, cx);
    }

    /// The saved list of an earlier version does not know which orgs the account is a member of.
    /// A sync started from it stops here, and [`Self::start_waiting`] starts it with the right
    /// drive. A guest in a call keeps its sync until the next list or start.
    fn take_guest_membership(&mut self, index: usize, cx: &App) {
        let account = &self.accounts[index];
        let changed: Vec<Org> = account
            .home
            .read(cx)
            .orgs
            .list
            .iter()
            .filter(|listed| {
                account
                    .guests
                    .iter()
                    .any(|guest| guest.org.id == listed.id && guest.org.member != listed.member)
                    && !self.guest_busy(index, &listed.id, cx)
            })
            .cloned()
            .collect();
        for listed in changed {
            if let Some(guest) = self.accounts[index]
                .guests
                .iter_mut()
                .find(|guest| guest.org.id == listed.id)
            {
                guest.org = listed;
                guest.open = None;
            }
        }
    }

    /// The org list, the sign-in marks and the watched orgs' new chats reach the home org only.
    fn share_account_orgs(&mut self, index: usize, cx: &mut Context<Self>) {
        self.take_guest_membership(index, cx);
        let account = &self.accounts[index];
        let loaded: HashSet<String> = account
            .guests
            .iter()
            .map(|guest| guest.org.id.clone())
            .collect();
        let home = account.home.clone();
        let state = home.read(cx);
        let (list, sign_in, live_blocked, unread) = (
            state.orgs.list.clone(),
            state.org_sign_in.clone(),
            state.org_live_blocked.clone(),
            state.org_unread.clone(),
        );
        let orgs: HashMap<EntityId, Org> = account
            .guests
            .iter()
            .map(|guest| (guest.state.entity_id(), guest.org.clone()))
            .collect();
        for other in self.account_states(index) {
            if other == home {
                continue;
            }
            // A guest kept open for its call keeps its own org, so it still knows who it is.
            let mut list = list.clone();
            if let Some(org) = orgs.get(&self.source_of(&other).entity_id())
                && !list.iter().any(|known| known.id == org.id)
            {
                list.push(org.clone());
            }
            other.update(cx, |state, cx| {
                state.take_org_list(list);
                state.org_sign_in = sign_in.clone();
                state.org_live_blocked = live_blocked.clone();
                for (org_id, chats) in &unread {
                    if !loaded.contains(org_id) {
                        state.org_unread.insert(org_id.clone(), chats.clone());
                    }
                }
                cx.notify();
            });
        }
    }

    /// A loaded org counts its unread chats in the account menu of every other loaded org.
    fn share_unread(&mut self, index: usize, source: &Entity<AppState>, cx: &mut Context<Self>) {
        let state = source.read(cx);
        let Some(org_id) = state.org().map(|org| org.id.clone()) else {
            return;
        };
        let chats: HashSet<String> = crate::notify::unread_conversation_ids(&state.sidebar)
            .into_iter()
            .map(str::to_owned)
            .collect();
        for other in self.account_states(index) {
            if other == *source {
                continue;
            }
            other.update(cx, |state, cx| {
                if state.org_unread.get(&org_id) != Some(&chats) {
                    state.org_unread.insert(org_id.clone(), chats.clone());
                    cx.notify();
                }
            });
        }
    }

    /// Every account menu counts the unread chats of the other accounts.
    fn share_account_unread(&mut self, cx: &mut Context<Self>) {
        let unread: Vec<(Account, usize)> = self
            .accounts
            .iter()
            .map(|account| {
                let sidebar = &account.home.read(cx).sidebar;
                let chats = crate::notify::unread_conversation_ids(sidebar).len();
                (account.setup.account.clone(), chats)
            })
            .collect();
        for state in self.states() {
            if state.read(cx).account_unread != unread {
                state.update(cx, |state, cx| {
                    state.account_unread = unread.clone();
                    cx.notify();
                });
            }
        }
    }

    /// The other windows' states of the same account and org, when no engine tells them about a
    /// change in `state`.
    fn untold_siblings(&self, state: &Entity<AppState>, cx: &App) -> Vec<Entity<AppState>> {
        if self.extras.is_empty() || !state.read(cx).shares_changes_by_store() {
            return Vec::new();
        }
        self.states()
            .into_iter()
            .filter(|other| other != state && other.read(cx).same_place(state.read(cx)))
            .collect()
    }

    fn share_sidebar(&mut self, state: &Entity<AppState>, cx: &mut Context<Self>) {
        for other in self.untold_siblings(state, cx) {
            // Equal once it has read the store again, which ends the exchange.
            if other.read(cx).sidebar != state.read(cx).sidebar {
                other.update(cx, |state, cx| state.reload_sidebar(cx));
            }
        }
    }

    fn share_messages(
        &mut self,
        state: &Entity<AppState>,
        conversation_id: &str,
        cx: &mut Context<Self>,
    ) {
        if let Some(count) = self.relayed.get_mut(&state.entity_id()) {
            *count -= 1;
            if *count == 0 {
                self.relayed.remove(&state.entity_id());
            }
            return;
        }
        for other in self.untold_siblings(state, cx) {
            *self.relayed.entry(other.entity_id()).or_default() += 1;
            other.update(cx, |_, cx| {
                cx.emit(AppEvent::Messages(conversation_id.to_owned()));
                cx.notify();
            });
        }
    }

    /// How further accounts are opened. Without it only the first account is there.
    pub fn set_opener(&mut self, opener: AccountOpener) {
        self.opener = Some(Arc::new(opener));
    }

    /// Before the window opens: the account it showed last time, or one that is signed in when
    /// the first account is not. A sign-in that was not finished is taken up again only after a
    /// restart of the app's own (`relaunched`), which may be part of it.
    pub fn show_start_account(&mut self, relaunched: bool, cx: &mut Context<Self>) {
        let Some(opener) = self.opener.clone() else {
            return;
        };
        let first = self.accounts[0].home.read(cx);
        let signed_out = first.mode.needs_email_prompt;
        let others = first.other_accounts();
        let last = first
            .store
            .meta(SHOWN_ACCOUNT_KEY)
            .ok()
            .flatten()
            .map(|name| Account::named(&name).unwrap_or_default());
        if last.as_ref() == Some(&first.account) && (relaunched || !signed_out) {
            return;
        }
        let last = last.filter(|last| {
            *last != first.account
                && (relaunched || others.iter().any(|known| known.account == *last))
        });
        let fallback = others
            .into_iter()
            .map(|known| known.account)
            .filter(|_| signed_out);
        for account in last.into_iter().chain(fallback) {
            if self.shown.read(cx).account == account {
                return;
            }
            if let Prepared::Session(session) = opener.prepare(account) {
                let opened = self.connect(&opener, *session, false, cx);
                let index = self.add_account(opened, cx);
                let target = self.current_state(index, cx);
                self.show_state(target, None, cx);
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                if let Some(browser) = &self.accounts[0].setup.browser {
                    browser.keep_in_background();
                }
                return;
            }
        }
    }

    /// Loads the other signed-in accounts behind the shown one, so their messages arrive and a
    /// switch to them is instant.
    pub fn load_others(&mut self, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            cx.background_executor().timer(LOAD_OTHERS_DELAY).await;
            this.update(cx, |orgs, cx| {
                for known in orgs.accounts[0].home.read(cx).other_accounts() {
                    orgs.open_account(known.account, Place::Background, cx);
                }
            })
            .ok();
        })
        .detach();
    }

    /// Another start of the app asked for `account`: the main window shows it.
    pub fn show_for_launch(&mut self, account: Account, cx: &mut Context<Self>) {
        self.open_account(account, Place::Window(WindowKey::Main), cx);
    }

    fn open_account(&mut self, account: Account, place: Place, cx: &mut Context<Self>) {
        let loaded = self
            .accounts
            .iter()
            .position(|known| known.setup.account == account);
        if let Some(index) = loaded {
            self.place(index, place, cx);
            return;
        }
        if let Some((_, places)) = self.opening.iter_mut().find(|(known, _)| *known == account) {
            if !places.contains(&place) {
                places.push(place);
            }
            return;
        }
        let Some(opener) = self.opener.clone() else {
            return;
        };
        self.opening.push((account.clone(), vec![place]));
        // Opening the cache reads the disk, and finishing a sign-out waits for a browser.
        let preparing = opener.clone();
        let wanted = account.clone();
        let prepared = cx.background_spawn(preparing.prepare_later(wanted));
        cx.spawn(async move |this, cx| {
            let prepared = prepared.await;
            this.update(cx, |orgs, cx| {
                orgs.finish_opening(&opener, account, prepared, cx)
            })
            .ok();
        })
        .detach();
    }

    fn finish_opening(
        &mut self,
        opener: &AccountOpener,
        account: Account,
        prepared: Prepared,
        cx: &mut Context<Self>,
    ) {
        let position = self.opening.iter().position(|(known, _)| *known == account);
        let places = position.map_or_else(Vec::new, |position| self.opening.remove(position).1);
        let wanted = places.iter().any(|place| *place != Place::Background);
        match prepared {
            Prepared::Session(session) => {
                let opened = self.connect(opener, *session, !wanted, cx);
                let restarted = self
                    .accounts
                    .iter()
                    .position(|known| known.setup.account == account);
                let index = match restarted {
                    Some(index) => self.replace_account(index, opened, cx),
                    None => self.add_account(opened, cx),
                };
                for place in places {
                    self.place(index, place, cx);
                }
            }
            // It runs in a process of its own, started with `--account`: bring that forward.
            Prepared::Elsewhere if wanted => {
                if let Err(error) = app_base::accounts::open(&account) {
                    let text = app_base::ui_locale::tr("notice.generic_detail")
                        .replace("%{detail}", &error.to_string());
                    self.front_state()
                        .clone()
                        .update(cx, |state, cx| state.raise_notice(text, None, cx));
                }
            }
            Prepared::Elsewhere | Prepared::SignedOut => {}
        }
    }

    fn connect(
        &self,
        opener: &AccountOpener,
        session: PreparedSession,
        background: bool,
        cx: &mut Context<Self>,
    ) -> OpenedAccount {
        let settings = self.accounts[0].home.read(cx).store.clone();
        opener.connect(session, settings, background, cx)
    }

    fn add_account(&mut self, opened: OpenedAccount, cx: &mut Context<Self>) -> usize {
        let account = self.loaded_account(opened, cx);
        self.accounts.push(account);
        self.share_account_unread(cx);
        self.follow_call(cx);
        self.accounts.len() - 1
    }

    fn loaded_account(&self, opened: OpenedAccount, cx: &mut Context<Self>) -> LoadedAccount {
        let OpenedAccount { home, setup } = opened;
        home.update(cx, |state, _| state.shown = false);
        attach(&home, cx);
        self.watch(&home, cx);
        if let Some(center) = crate::views::shell::notification_center(cx) {
            center.update(cx, |center, _| center.watch_home(&home));
        }
        LoadedAccount {
            start_org: setup.start_org.clone(),
            gone_after_call: HashSet::new(),
            setup,
            guests: Vec::new(),
            current: home.clone(),
            _subscription: cx.subscribe(&home, Self::on_state_event),
            home,
        }
    }

    fn replace_account(
        &mut self,
        index: usize,
        opened: OpenedAccount,
        cx: &mut Context<Self>,
    ) -> usize {
        let account = self.loaded_account(opened, cx);
        let home = account.home.clone();
        let old = std::mem::replace(&mut self.accounts[index], account);
        for state in old.states() {
            self.replace_state(state, &home, cx);
        }
        self.follow_call(cx);
        index
    }

    fn place(&mut self, index: usize, place: Place, cx: &mut Context<Self>) {
        match place {
            Place::Window(window) => {
                let target = self.current_state(index, cx);
                self.show_in(window, target, None, cx);
            }
            Place::NewWindow => {
                let target = self.current_state(index, cx);
                self.open_window(target, cx);
            }
            Place::Background => {
                let home = self.accounts[index].home.clone();
                if !home.read(cx).mode.needs_email_prompt
                    && self.accounts[index].start_org.is_none()
                {
                    cx.emit(LoadedOrgsEvent::Ready(home));
                }
            }
        }
    }

    /// The first account and one whose sync already runs need a new process; a sign-in that has
    /// only asked for the email starts over in place.
    fn restart(&mut self, index: usize, restart: Restart, cx: &mut Context<Self>) {
        let account = &self.accounts[index];
        let waiting = account.home.read(cx).mode.needs_email_prompt;
        let Some(opener) = self.opener.clone().filter(|_| index > 0 && waiting) else {
            account
                .home
                .update(cx, |state, cx| state.relaunch_process(restart, cx));
            return;
        };
        let account = account.setup.account.clone();
        if self.opening.iter().any(|(known, _)| *known == account) {
            return;
        }
        self.opening.push((account.clone(), Vec::new()));
        let prepared = cx.background_spawn(opener.clone().prepare_later(account.clone()));
        cx.spawn(async move |this, cx| {
            let prepared = prepared.await;
            this.update(cx, |orgs, cx| {
                orgs.finish_opening(&opener, account, prepared, cx)
            })
            .ok();
        })
        .detach();
    }

    fn mirror(source: &Entity<AppState>, cx: &mut Context<Self>) -> Mirror {
        let mirror = source.read(cx).mirror();
        let events = source.read(cx).events_so_far();
        let state = cx.new(|_| mirror);
        source.update(cx, |source, _| source.add_mirror(state.downgrade()));
        attach(&state, cx);
        state.update(cx, |state, cx| {
            for event in events {
                state.apply(event, cx);
            }
        });
        Mirror {
            source: source.clone(),
            _subscription: cx.subscribe(&state, Self::on_state_event),
            state,
        }
    }

    /// Opens a window beside the others on the account and org of `source`.
    fn open_window(&mut self, source: Entity<AppState>, cx: &mut Context<Self>) {
        let mirror = Self::mirror(&source, cx);
        let shown = mirror.state.clone();
        shown.update(cx, |state, _| state.shown = true);
        let id = self.next_extra;
        self.next_extra += 1;
        self.extras.push(ExtraWindow {
            id,
            handle: None,
            shown,
            mirrors: vec![mirror],
        });
        let offset = self.extras.len();
        self.bring_forward(&source);
        self.share_account_unread(cx);
        // The window draws right away and reads the loaded orgs, which are being updated here.
        cx.defer(move |cx| {
            let options = crate::extra_window_options(offset, cx);
            let opened = gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| MainRoot::beside(id, window, cx))
            });
            let Some(orgs) = handle(cx) else {
                return;
            };
            orgs.update(cx, |orgs, cx| match opened {
                Ok((window, _)) => {
                    if let Some(extra) = orgs.extras.iter_mut().find(|extra| extra.id == id) {
                        extra.handle = Some(window.into());
                    }
                    orgs.activate(WindowKey::Extra(id), cx);
                }
                Err(error) => {
                    log::error!("failed to open another window: {error}");
                    orgs.drop_extra(id, cx);
                }
            });
            cx.activate(true);
        });
    }

    fn close_extra(&mut self, window: WindowId, cx: &mut Context<Self>) -> bool {
        let id = self
            .extras
            .iter()
            .find(|extra| {
                extra
                    .handle
                    .is_some_and(|handle| handle.window_id() == window)
            })
            .map(|extra| extra.id);
        if let Some(id) = id {
            self.drop_extra(id, cx);
        }
        id.is_some()
    }

    fn drop_extra(&mut self, id: u64, cx: &mut Context<Self>) {
        let Some(position) = self.extras.iter().position(|extra| extra.id == id) else {
            return;
        };
        let extra = self.extras.remove(position);
        if self.front == WindowKey::Extra(id) {
            self.front = WindowKey::Main;
            self.follow_front(cx);
        }
        for mirror in extra.mirrors {
            mirror.state.update(cx, |state, _| state.shown = false);
            self.close_state(&mirror.state, cx);
            // A call goes on in its own window.
            if mirror.state.read(cx).call.is_some() {
                self.lingering.push(mirror);
            }
        }
        self.follow_call(cx);
    }
}

/// The root of a window that shows accounts: the shown state's views. Each state keeps its own
/// views once shown, so switching back finds its chat, scroll position and drafts as they were.
pub struct MainRoot {
    window: WindowKey,
    shells: Vec<(Entity<AppState>, Entity<AppShell>)>,
    shown: Entity<AppShell>,
    fade: Option<SwitchFade>,
    /// Built ahead, drawn under the shown views for a moment.
    warming: Option<Entity<AppShell>>,
    _subscriptions: [Subscription; 3],
}

/// The views shown before a switch. They fade out over the new ones, which are drawn at full
/// strength from the start and need no work while the fade runs.
struct SwitchFade {
    from: Entity<AppShell>,
    switched: Instant,
    frames: u32,
    /// Set once the new views have settled; until then only the old ones are visible.
    started: Option<Instant>,
}

impl SwitchFade {
    /// Counts a frame. Returns how far the fade is, 1 at its end, or `None` before it starts.
    fn advance(&mut self, settled: bool) -> Option<f32> {
        // The window was hidden and did not draw: nobody saw the old views go.
        if self.frames == 0 && self.switched.elapsed() >= SETTLE_LIMIT {
            return Some(1.);
        }
        self.frames += 1;
        let ready =
            (settled && self.frames > SETTLE_FRAMES) || self.switched.elapsed() >= SETTLE_LIMIT;
        if self.started.is_none() && ready {
            self.started = Some(Instant::now());
        }
        self.started
            .map(|started| (started.elapsed().as_secs_f32() / SWITCH_FADE.as_secs_f32()).min(1.))
    }
}

impl MainRoot {
    pub fn new(
        open_target: Option<OpenTarget>,
        startup: Startup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> MainRoot {
        MainRoot::on(WindowKey::Main, open_target, startup, window, cx)
    }

    /// The root of a window beside the main one.
    fn beside(id: u64, window: &mut Window, cx: &mut Context<Self>) -> MainRoot {
        MainRoot::on(WindowKey::Extra(id), None, Startup::default(), window, cx)
    }

    fn on(
        key: WindowKey,
        open_target: Option<OpenTarget>,
        startup: Startup,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> MainRoot {
        let orgs = handle(cx).expect("loaded orgs are installed before the main window");
        let state = orgs.read(cx).shown_in(key).clone();
        let shell = cx.new(|cx| AppShell::new(state.clone(), open_target, startup, window, cx));
        orgs.update(cx, |orgs, cx| orgs.follow_call(cx));
        let activation = cx.observe_window_activation(window, move |_, window, cx| {
            if window.is_window_active()
                && let Some(orgs) = handle(cx)
            {
                orgs.update(cx, |orgs, cx| orgs.activate(key, cx));
            }
        });
        let root = MainRoot {
            window: key,
            shells: vec![(state, shell.clone())],
            shown: shell,
            fade: None,
            warming: None,
            _subscriptions: [
                cx.subscribe_in(&orgs, window, Self::on_orgs_event),
                activation,
                cx.on_focus_lost(window, Self::refocus_shown_shell),
            ],
        };
        root.claim_close(window, cx);
        root
    }

    fn on_orgs_event(
        &mut self,
        orgs: &Entity<LoadedOrgs>,
        event: &LoadedOrgsEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            LoadedOrgsEvent::Shown { window: key, open } if *key == self.window => {
                let state = orgs.read(cx).shown_in(self.window).clone();
                let shell = match self.shell_of(&state) {
                    Some(shell) => {
                        shell.update(cx, |shell, cx| {
                            shell.come_back(open.is_none(), window, cx);
                            if let Some(open) = open.clone() {
                                shell.open_later(open, cx);
                            }
                        });
                        shell
                    }
                    None => self.build_shell(state, open.clone(), window, cx),
                };
                if shell != self.shown {
                    // A fade that still runs goes on stepping for this one.
                    let stepping = self.fade.is_some();
                    self.end_fade(cx);
                    let from = std::mem::replace(&mut self.shown, shell);
                    if !cx.reduce_motion() {
                        self.fade = Some(SwitchFade {
                            from,
                            switched: Instant::now(),
                            frames: 0,
                            started: None,
                        });
                        if !stepping {
                            cx.on_next_frame(window, Self::step_fade);
                        }
                    }
                    self.warming = None;
                }
                cx.notify();
            }
            LoadedOrgsEvent::Shown { .. } => {}
            LoadedOrgsEvent::Ready(state) => {
                if self.window == WindowKey::Main {
                    self.build_ahead(state.clone(), window, cx);
                }
            }
            LoadedOrgsEvent::Closed(state) => {
                self.end_fade(cx);
                self.warming = None;
                self.shells.retain(|(known, _)| known != state);
                window.refresh();
            }
        }
    }

    /// Runs before each frame of a switch. Only the leaving views change, so only they are laid
    /// out again; a refresh of the window would do that to both accounts on every frame.
    fn step_fade(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let settled = self.shown.read(cx).settled(cx);
        let Some(fade) = &mut self.fade else {
            return;
        };
        let progress = fade.advance(settled);
        if progress.is_some_and(|progress| progress >= 1.) {
            self.end_fade(cx);
            return;
        }
        if let Some(progress) = progress {
            let from = fade.from.clone();
            let kept = from.read(cx).kept_in(self.shown.read(cx), cx);
            let opacity = 1. - ease_in_out(progress);
            from.update(cx, |shell, cx| {
                shell.set_leaving(Some(Leaving { opacity, kept }), cx)
            });
        }
        cx.on_next_frame(window, Self::step_fade);
        cx.notify();
    }

    fn end_fade(&mut self, cx: &mut Context<Self>) {
        if let Some(fade) = self.fade.take() {
            fade.from
                .update(cx, |shell, cx| shell.set_leaving(None, cx));
            cx.notify();
        }
    }

    fn shell_of(&self, state: &Entity<AppState>) -> Option<Entity<AppShell>> {
        self.shells
            .iter()
            .find(|(known, _)| known == state)
            .map(|(_, shell)| shell.clone())
    }

    fn build_shell(
        &mut self,
        state: Entity<AppState>,
        open: Option<OpenTarget>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Entity<AppShell> {
        let shell = cx.new(|cx| AppShell::new(state.clone(), open, Startup::default(), window, cx));
        self.shells.push((state, shell.clone()));
        self.claim_close(window, cx);
        shell
    }

    /// Builds the views of an account nobody has looked at yet, so the first switch to it has
    /// nothing left to do.
    fn build_ahead(
        &mut self,
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(BUILD_AHEAD_DELAY).await;
            this.update_in(cx, |this, window, cx| {
                let loaded =
                    handle(cx).is_some_and(|orgs| orgs.read(cx).synced_states().contains(&state));
                if !loaded || this.shell_of(&state).is_some() {
                    return;
                }
                // The new views take the focus; the user is typing in the shown ones.
                let focused = window.focused(cx);
                let shell = this.build_shell(state, None, window, cx);
                if let Some(focused) = focused {
                    window.focus(&focused, cx);
                }
                this.warming = Some(shell);
                cx.notify();
            })
            .ok();
            cx.background_executor().timer(WARM_UP).await;
            this.update(cx, |this, cx| {
                this.warming = None;
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// A focused element can vanish, like a call button when the call ends; shortcuts then
    /// still need the shell.
    fn refocus_shown_shell(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.shown
            .update(cx, |shell, cx| shell.restore_focus(window, cx));
    }

    /// The platform keeps one close handler per window, the last one set: every new shell sets its
    /// own, so the root sets it again for whichever shell it shows.
    fn claim_close(&self, window: &mut Window, cx: &mut Context<Self>) {
        let root = cx.weak_entity();
        window.on_window_should_close(cx, move |window, cx| {
            root.update(cx, |root, cx| {
                root.shown
                    .update(cx, |shell, cx| shell.may_close(window, cx))
            })
            .unwrap_or(true)
        });
    }
}

impl Render for MainRoot {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let layer = |shell: &Entity<AppShell>| div().absolute().inset_0().child(shell.clone());
        let root = div().relative().size_full();
        match (&self.fade, &self.warming) {
            (Some(fade), _) => root.child(LeavingLayers::new(
                layer(&fade.from),
                layer(&self.shown).occlude(),
            )),
            (None, Some(warming)) => root
                .child(layer(warming))
                .child(layer(&self.shown).occlude()),
            (None, None) => root.child(layer(&self.shown)),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui_kit::{
        AnyWindowHandle, AppContext as _, Entity, TestAppContext, VisualTestContext, WindowOptions,
        px, size,
    };
    use store::Store;
    use store::account::Account;

    use super::{
        BUILD_AHEAD_DELAY, GuestSetup, LOAD_OTHERS_DELAY, LoadedOrgs, MainRoot, SETTLE_FRAMES,
        SWITCH_FADE, has_extra_windows, install, note_closed,
    };
    use crate::account_actions::OpenIn;
    use crate::account_opener::{AccountOpener, RunningSessions};
    use crate::app_state::{AppHandle, AppState, Mode, Selection};
    use crate::views::shell::Startup;
    use crate::views::status_menu::OTHER_ACCOUNT_TAG;

    fn org(id: &str, name: &str, guest: bool) -> app_base::orgs::Org {
        app_base::orgs::Org {
            id: id.into(),
            name: name.into(),
            guest,
            member: false,
        }
    }

    #[gpui_kit::test]
    fn a_guest_org_opens_beside_the_home_org_and_leaves_after_a_refusal(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mode = Mode {
            demo: true,
            ..Mode::default()
        };
        let guest = org("00000000-0000-4000-8000-00000000fab1", "Fabrikam", true);
        let home = cx.update(|cx| {
            cx.new(|_| {
                let mut state = AppState::new(Arc::new(Store::open_in_memory().unwrap()), mode);
                state.orgs.list = vec![org("home", "Contoso", false), guest.clone()];
                state
            })
        });
        let setup = GuestSetup {
            account: Account::named("loaded-orgs-test").unwrap(),
            mode,
            database: Some("copy.sqlite3".into()),
            start_org: Some(guest.clone()),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            browser: None,
            #[cfg(windows)]
            task_dialog_host: None,
        };
        let orgs = cx.update(|cx| install(home.clone(), setup, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            let shown = orgs.read(cx).shown().clone();
            assert_ne!(shown, home);
            assert_eq!(shown.read(cx).org(), Some(&guest));
            assert_eq!(shown.read(cx).database, Some("copy.sqlite3".into()));
            assert!(shown.read(cx).shown && !home.read(cx).shown);
            assert_eq!(cx.global::<AppHandle>().0, shown);
            assert_eq!(orgs.read(cx).states().len(), 2);

            shown.update(cx, |state, cx| state.leave_guest_org(cx));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(*orgs.read(cx).shown(), home);
            let guest_state = orgs.read(cx).states()[1].clone();
            guest_state.update(cx, |state, cx| {
                state.apply(
                    crate::backend::BackendEvent::GuestOrgRefused(guest.id.clone()),
                    cx,
                )
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(orgs.read(cx).states(), vec![home.clone()]);
            assert!(home.read(cx).org_needs_sign_in(&guest));
            home.update(cx, |state, cx| state.switch_org(&guest, None, cx));
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(orgs.read(cx).states().len(), 2);
            assert!(!home.read(cx).org_needs_sign_in(&guest));
        });
    }

    /// The demo with its two accounts in a main window.
    fn demo_window(cx: &mut TestAppContext) -> (AnyWindowHandle, Entity<LoadedOrgs>) {
        cx.update(gpui_kit::init);
        let arguments = crate::Arguments {
            demo: true,
            ..Default::default()
        };
        let session = crate::account_session::AccountSession::open(Account::default(), &arguments);
        cx.update(|cx| {
            crate::theme::apply(cx);
            crate::views::shell::bind_keys(cx);
            let (store, mode, setup) = (session.store.clone(), session.mode, session.guests());
            let home = cx.new(|_| {
                let mut state = AppState::new(store, mode);
                session.connect(&mut state);
                state
            });
            let user_input = crate::user_activity::UserInput::new();
            crate::views::shell::install_globals(&home, user_input, cx);
            crate::demo::start_account_session(&home, cx);
            let orgs = install(home, setup, cx);
            orgs.update(cx, |orgs, cx| {
                orgs.set_opener(AccountOpener::new(&arguments, RunningSessions::default()));
                orgs.load_others(cx);
            });
            let window = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                cx.new(|cx| MainRoot::new(None, Startup::default(), window, cx))
            })
            .expect("open the main window")
            .0;
            (window, orgs)
        })
    }

    fn settle(cx: &mut TestAppContext) {
        cx.run_until_parked();
        cx.executor()
            .advance_clock(LOAD_OTHERS_DELAY + BUILD_AHEAD_DELAY * 2);
        cx.run_until_parked();
    }

    fn other_account(orgs: &Entity<LoadedOrgs>, cx: &TestAppContext) -> Account {
        orgs.read_with(cx, |orgs, cx| {
            orgs.shown().read(cx).other_accounts()[0].account.clone()
        })
    }

    #[gpui_kit::test]
    fn an_account_opens_in_the_same_window_and_the_first_one_stays(cx: &mut TestAppContext) {
        let (window, orgs) = demo_window(cx);
        settle(cx);
        let first = orgs.read_with(cx, |orgs, _| orgs.shown().clone());
        let account = other_account(&orgs, cx);
        // It syncs behind the first one before anybody asked for it.
        assert_eq!(orgs.read_with(cx, |orgs, _| orgs.homes().len()), 2);
        assert_eq!(cx.windows().len(), 1);
        let selected = first.read_with(cx, |state, _| state.selection.clone());

        first.update(cx, |state, cx| {
            state.open_account(Some(account.clone()), OpenIn::ThisWindow, cx)
        });
        cx.run_until_parked();
        let second = orgs.read_with(cx, |orgs, _| orgs.shown().clone());
        assert_eq!(cx.windows().len(), 1);
        cx.update(|cx| {
            assert!(second.read(cx).account == account);
            assert!(second.read(cx).shown && !first.read(cx).shown);
            assert_eq!(cx.global::<AppHandle>().0, second);
        });
        // The views of the first account stay under the new ones only while those fade in.
        let fading = |cx: &mut TestAppContext| {
            let host = window
                .downcast::<gpui_kit::component::Root>()
                .expect("the main window");
            let root = host.read_with(cx, |host, _| host.view().clone()).unwrap();
            let root = root.downcast::<MainRoot>().expect("the account views");
            root.read_with(cx, |root, _| root.fade.is_some())
        };
        assert!(fading(cx));
        // No splash and no loading rows: the views were ready before the switch.
        let shell = cx.update(|cx| {
            let host = window.downcast::<gpui_kit::component::Root>().unwrap();
            let root = host.read(cx).unwrap().view().clone();
            root.downcast::<MainRoot>().unwrap().read(cx).shown.clone()
        });
        assert!(shell.read_with(cx, |shell, cx| shell.settled(cx) && !shell.splash_is_up()));
        let draw = |cx: &mut TestAppContext| {
            window
                .update(cx, |_, window, cx| {
                    window.simulate_next_frame(cx);
                    window.draw(cx).clear(cx);
                })
                .unwrap()
        };
        (0..=SETTLE_FRAMES).for_each(|_| draw(cx));
        // Only the views of the first account change while the fade runs, and they end up whole.
        let left = cx.update(|cx| {
            let host = window.downcast::<gpui_kit::component::Root>().unwrap();
            let root = host.read(cx).unwrap().view().clone();
            let root = root.downcast::<MainRoot>().unwrap();
            root.read(cx).shell_of(&first).unwrap()
        });
        assert!(left.read_with(cx, |shell, _| shell.is_leaving()));
        assert!(shell.read_with(cx, |shell, _| !shell.is_leaving()));
        std::thread::sleep(SWITCH_FADE);
        draw(cx);
        assert!(!fading(cx));
        assert!(left.read_with(cx, |shell, _| !shell.is_leaving()));

        let back = first.read_with(cx, |state, _| state.account.clone());
        second.update(cx, |state, cx| {
            state.open_account(Some(back), OpenIn::ThisWindow, cx)
        });
        cx.run_until_parked();
        assert_eq!(orgs.read_with(cx, |orgs, _| orgs.shown().clone()), first);
        assert_eq!(
            first.read_with(cx, |state, _| state.selection.clone()),
            selected
        );
    }

    #[gpui_kit::test]
    fn the_account_menu_switches_the_window(cx: &mut TestAppContext) {
        let (window, orgs) = demo_window(cx);
        settle(cx);
        let account = other_account(&orgs, cx);
        let mut visual = VisualTestContext::from_window(window, cx);
        visual.simulate_resize(size(px(1280.), px(1000.)));
        for selector in ["shell/title-bar/own-status", OTHER_ACCOUNT_TAG] {
            visual.run_until_parked();
            visual.update(|window, cx| window.draw(cx).clear(cx));
            let target = visual.debug_bounds(selector).expect(selector);
            visual.simulate_click(target.center(), Default::default());
        }
        visual.run_until_parked();
        assert!(orgs.read_with(cx, |orgs, cx| orgs.shown().read(cx).account == account));
        assert_eq!(cx.windows().len(), 1);
    }

    #[gpui_kit::test]
    fn a_second_window_shows_the_same_account_with_a_chat_of_its_own(cx: &mut TestAppContext) {
        let (_, orgs) = demo_window(cx);
        settle(cx);
        let main = orgs.read_with(cx, |orgs, _| orgs.shown().clone());
        main.update(cx, |state, cx| state.open_another_window(cx));
        cx.run_until_parked();
        assert_eq!(cx.windows().len(), 2);
        let other = orgs.read_with(cx, |orgs, _| orgs.front_state().clone());
        assert_ne!(other, main);
        let chats = main.read_with(cx, |state, _| state.sidebar.chats.clone());
        let selection = |index: usize| Selection::Chat(chats[index].id.clone());
        main.update(cx, |state, cx| state.select(selection(0), cx));
        other.update(cx, |state, cx| state.select(selection(1), cx));
        cx.run_until_parked();
        cx.update(|cx| {
            assert!(main.read(cx).same_place(other.read(cx)));
            assert!(main.read(cx).shown && other.read(cx).shown);
            assert_eq!(main.read(cx).selection, Some(selection(0)));
            assert_eq!(other.read(cx).selection, Some(selection(1)));
        });
    }

    #[gpui_kit::test]
    fn another_account_opens_in_a_window_of_its_own(cx: &mut TestAppContext) {
        let (main_window, orgs) = demo_window(cx);
        settle(cx);
        let main = orgs.read_with(cx, |orgs, _| orgs.shown().clone());
        let account = other_account(&orgs, cx);
        main.update(cx, |state, cx| {
            state.open_account(Some(account.clone()), OpenIn::NewWindow, cx)
        });
        cx.run_until_parked();
        cx.update(|cx| {
            let orgs = orgs.read(cx);
            assert_eq!(*orgs.shown(), main);
            assert!(orgs.front_state().read(cx).account == account);
        });
        let extra = cx
            .windows()
            .into_iter()
            .find(|window| *window != main_window)
            .expect("the second window");
        cx.update(|cx| {
            let extra_id = extra.window_id();
            extra
                .update(cx, |_, window, _| window.remove_window())
                .unwrap();
            assert!(note_closed(extra_id, cx));
            assert!(!has_extra_windows(cx));
            assert_eq!(*orgs.read(cx).front_state(), main);
            // The account goes on syncing.
            assert_eq!(orgs.read(cx).homes().len(), 2);
        });
    }

    /// Prints how long a switch takes; run with `--ignored --nocapture`.
    #[gpui_kit::test]
    #[ignore]
    fn switch_time(cx: &mut TestAppContext) {
        let (window, orgs) = demo_window(cx);
        settle(cx);
        for _ in 0..4 {
            let shown = orgs.read_with(cx, |orgs, _| orgs.shown().clone());
            let account = other_account(&orgs, cx);
            let started = std::time::Instant::now();
            shown.update(cx, |state, cx| {
                state.open_account(Some(account), OpenIn::ThisWindow, cx)
            });
            cx.run_until_parked();
            window
                .update(cx, |_, window, cx| window.draw(cx).clear(cx))
                .unwrap();
            println!("switch: {:?}", started.elapsed());
        }
    }

    #[gpui_kit::test]
    fn an_open_guest_org_that_removed_the_account_closes_and_leaves_the_list(
        cx: &mut TestAppContext,
    ) {
        cx.update(gpui_kit::init);
        let mode = Mode {
            demo: true,
            ..Mode::default()
        };
        let guest = org("00000000-0000-4000-8000-00000000fab1", "Fabrikam", true);
        let home = cx.update(|cx| {
            cx.new(|_| {
                let mut state = AppState::new(Arc::new(Store::open_in_memory().unwrap()), mode);
                state.orgs.list = vec![org("home", "Contoso", false), guest.clone()];
                state
            })
        });
        let setup = GuestSetup {
            account: Account::named("loaded-orgs-test").unwrap(),
            mode,
            database: Some("copy.sqlite3".into()),
            start_org: Some(guest.clone()),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            browser: None,
            #[cfg(windows)]
            task_dialog_host: None,
        };
        let orgs = cx.update(|cx| install(home.clone(), setup, cx));
        cx.run_until_parked();
        cx.update(|cx| {
            let shown = orgs.read(cx).shown().clone();
            assert_eq!(shown.read(cx).org(), Some(&guest));
            // A call holds the org open until it ends, whatever the backend says next.
            let (handle, _control) = calling::call_channel();
            let call = crate::call::ActiveCall::new(
                1,
                crate::call::CallModel::meeting("Standup", false),
                handle.commands,
                None,
                handle.video,
            );
            shown.update(cx, |state, cx| {
                state.call = Some(call);
                state.apply(crate::backend::BackendEvent::OrgGone(guest.id.clone()), cx)
            });
            // The watch of the home org may report it too: the home list drops it at once.
            home.update(cx, |state, cx| {
                state.apply(crate::backend::BackendEvent::OrgGone(guest.id.clone()), cx)
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(orgs.read(cx).states().len(), 2);
            assert_eq!(home.read(cx).orgs.list, [org("home", "Contoso", false)]);
            let shown = orgs.read(cx).shown().clone();
            assert_eq!(shown.read(cx).org(), Some(&guest));
            shown.update(cx, |state, cx| {
                state.call = None;
                cx.emit(crate::app_state::AppEvent::Call);
            });
        });
        cx.executor()
            .advance_clock(std::time::Duration::from_secs(2));
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(*orgs.read(cx).shown(), home);
            assert_eq!(orgs.read(cx).states(), vec![home.clone()]);
            assert_eq!(home.read(cx).orgs.list, [org("home", "Contoso", false)]);
            assert!(!home.read(cx).org_needs_sign_in(&guest));
        });
    }

    #[gpui_kit::test]
    fn refused_guest_waits_for_held_call_and_removal_withdraws_presence(cx: &mut TestAppContext) {
        cx.update(gpui_kit::init);
        let mode = Mode {
            demo: true,
            ..Mode::default()
        };
        let guest = org("00000000-0000-4000-8000-00000000fab2", "Fabrikam", true);
        let (home_presence, home_rx) = state::call::actions::CallPresenceHandle::new();
        let (guest_presence, guest_rx) = state::call::actions::CallPresenceHandle::new();
        let home = cx.update(|cx| {
            cx.new(|_| {
                let mut state = AppState::new(Arc::new(Store::open_in_memory().unwrap()), mode);
                state.orgs.list = vec![org("home", "Contoso", false), guest.clone()];
                state.set_call_presence(home_presence);
                state
            })
        });
        let setup = GuestSetup {
            account: Account::named("loaded-orgs-presence-test").unwrap(),
            mode,
            database: None,
            start_org: Some(guest.clone()),
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            browser: None,
            #[cfg(windows)]
            task_dialog_host: None,
        };
        let orgs = cx.update(|cx| install(home.clone(), setup, cx));
        cx.run_until_parked();

        let (cmd_tx, _cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (upd_tx, _upd_rx) = tokio::sync::mpsc::unbounded_channel();
        cx.update(|cx| {
            let guest_state = orgs.read(cx).states()[1].clone();
            guest_state.update(cx, |state, cx| {
                state.set_call_presence(guest_presence);
                let mut model =
                    crate::call::CallModel::people("Bea", &[("8:orgid:bea".into(), "Bea".into())]);
                model.apply(calling::CallUpdate::State(calling::CallState::Connected {
                    since: std::time::Instant::now(),
                }));
                model.apply(calling::CallUpdate::Hold(calling::HoldState::Local));
                state.held_call = Some(crate::call::ActiveCall::new(
                    1,
                    model,
                    cmd_tx,
                    None,
                    calling::VideoHub::new(upd_tx),
                ));
                state.sync_call_presence();
                assert_eq!(*guest_rx.borrow(), chatsvc::EndpointPresence::InACall);
                assert_eq!(*home_rx.borrow(), chatsvc::EndpointPresence::Available);

                // Refusal while only a held call remains must wait for the held call to finish.
                state.apply(
                    crate::backend::BackendEvent::GuestOrgRefused(guest.id.clone()),
                    cx,
                );
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(orgs.read(cx).states().len(), 2);
            assert_eq!(*guest_rx.borrow(), chatsvc::EndpointPresence::InACall);
            assert_eq!(*home_rx.borrow(), chatsvc::EndpointPresence::Available);

            // Removing the guest withdraws its presence back to Available without affecting home.
            let guest_state = orgs.read(cx).states()[1].clone();
            guest_state.update(cx, |_, cx| {
                cx.emit(crate::app_state::AppEvent::Org(
                    crate::org_actions::OrgRequest::Refused(guest.id.clone()),
                ));
            });
        });
        cx.run_until_parked();
        cx.update(|cx| {
            assert_eq!(orgs.read(cx).states(), vec![home.clone()]);
            assert_eq!(*guest_rx.borrow(), chatsvc::EndpointPresence::Available);
            assert_eq!(*home_rx.borrow(), chatsvc::EndpointPresence::Available);
        });
    }
}
