//! Opens further accounts in the running app: their cache off the UI thread, then their state,
//! sign-in browser and sync. The first account is opened by `main`.

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use app_base::{accounts, diagnostics};
use app_desktop::single_instance;
use gpui_kit::*;
use state::presence_link::Unregister;
use store::Store;
use store::account::Account;

use crate::Arguments;
use crate::account_session::AccountSession;
use crate::app_state::AppState;
use crate::loaded_orgs::GuestSetup;
use crate::views::app_hooks::UserInputHandle;

/// What the open accounts leave running, for the end of the process.
#[derive(Clone, Default)]
pub struct RunningSessions(Arc<Mutex<Vec<Running>>>);

struct Running {
    presence: Unregister,
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    browser: Option<crate::linux_browser::BrowserHost>,
}

impl RunningSessions {
    pub fn add(&self, session: &AccountSession) {
        if let Ok(mut running) = self.0.lock() {
            running.push(Running {
                presence: session.presence(),
                #[cfg(any(target_os = "linux", target_os = "macos"))]
                browser: session.browser(),
            });
        }
    }

    /// Unregisters the presence endpoints, all within `timeout`.
    pub fn unregister_presence(&self, timeout: Duration) {
        let presences = self.0.lock().map_or_else(
            |_| Vec::new(),
            |running| running.iter().map(|one| one.presence.clone()).collect(),
        );
        at_once(presences, |presence| presence.on_exit(timeout));
    }

    /// Stops the sign-in browsers side by side: each may take seconds.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    pub fn stop_browsers(&self) {
        let browsers = self.0.lock().map_or_else(
            |_| Vec::new(),
            |mut running| {
                running
                    .iter_mut()
                    .filter_map(|one| one.browser.take())
                    .collect::<Vec<_>>()
            },
        );
        at_once(browsers, |browser| browser.stop());
    }
}

fn at_once<T: Send>(items: Vec<T>, act: impl Fn(T) + Sync) {
    std::thread::scope(|scope| {
        for item in items {
            scope.spawn(|| act(item));
        }
    });
}

/// An account whose cache is open and whose sync has not started.
pub struct PreparedSession {
    session: AccountSession,
    /// Why its last sign-out could not finish.
    notice: Option<&'static str>,
}

pub enum Prepared {
    Session(Box<PreparedSession>),
    /// Another process runs the account.
    Elsewhere,
    /// Its sign-out had not finished yet and has now: the account is gone.
    SignedOut,
}

pub struct OpenedAccount {
    pub home: Entity<AppState>,
    pub setup: GuestSetup,
}

pub struct AccountOpener {
    arguments: Arguments,
    running: RunningSessions,
    /// The accounts this process answers launches for.
    claimed: Mutex<HashSet<String>>,
}

impl AccountOpener {
    pub fn new(arguments: &Arguments, running: RunningSessions) -> AccountOpener {
        AccountOpener {
            // The other flags are about the first account and its first window.
            arguments: Arguments {
                demo: arguments.demo,
                read_only: arguments.read_only,
                demo_sync: arguments.demo_sync,
                ..Arguments::default()
            },
            running,
            claimed: Mutex::default(),
        }
    }

    /// Opens the account's cache. Blocks on the disk, and on a browser that a sign-out has to
    /// stop.
    pub fn prepare(&self, account: Account) -> Prepared {
        let mut notice = None;
        if !self.arguments.demo {
            if !self.claim(&account) {
                return Prepared::Elsewhere;
            }
            if crate::sign_out::is_pending(&account) {
                notice = crate::sign_out::finish_pending(&account);
                if notice.is_none() {
                    return Prepared::SignedOut;
                }
            }
            crate::views::image_viewer::remove_opened_pictures(&account, None);
        }
        let session = AccountSession::open(account, &self.arguments);
        Prepared::Session(Box::new(PreparedSession { session, notice }))
    }

    pub async fn prepare_later(self: Arc<Self>, account: Account) -> Prepared {
        self.prepare(account)
    }

    fn claim(&self, account: &Account) -> bool {
        let name = account.scoped(crate::single_instance::NAME).into_owned();
        let mut claimed = self
            .claimed
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        claimed.contains(&name) || {
            let free = single_instance::claim_also(&name);
            if free {
                claimed.insert(name);
            }
            free
        }
    }

    /// Starts the account's sign-in browser and sync. The app's settings stay in `settings`.
    /// `background`: no window shows the account yet.
    pub fn connect(
        &self,
        prepared: PreparedSession,
        settings: Arc<Store>,
        background: bool,
        cx: &mut App,
    ) -> OpenedAccount {
        let PreparedSession {
            mut session,
            notice,
        } = prepared;
        session.store.take_app_settings_from(settings);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        {
            session.background = background;
        }
        #[cfg(windows)]
        let _ = background;
        let user_input = cx.global::<UserInputHandle>().0.clone();
        #[cfg(windows)]
        session.start(&self.arguments, &user_input, crate::sign_in_window_title());
        #[cfg(not(windows))]
        session.start(&self.arguments, &user_input);
        self.running.add(&session);
        let (store, mode, setup) = (session.store.clone(), session.mode, session.guests());
        let mut events = None;
        let home = cx.new(|_| {
            let mut state = AppState::new(store, mode);
            events = session.connect(&mut state);
            state
        });
        if let Some(key) = notice {
            home.update(cx, |state, cx| {
                state.raise_notice(app_base::ui_locale::tr(key), None, cx)
            });
        }
        if mode.demo {
            crate::demo::start_account_session(&home, cx);
        } else {
            list_account(&home, cx);
        }
        if let Some(events) = events {
            events.forward(home.clone(), cx);
        }
        OpenedAccount { home, setup }
    }
}

/// Keeps this account's name and address where the account menus of the others find them.
pub fn list_account(state: &Entity<AppState>, cx: &mut App) {
    let mut listed = None;
    let mut list = move |state: &AppState| {
        let Some(me) = &state.directory.me else {
            return;
        };
        let profile = accounts::Profile {
            name: me.display_name.clone(),
            email: state.own_email.clone(),
            presence: state.own_presence_kind().name(),
        };
        if listed.as_ref() == Some(&profile) {
            return;
        }
        if let Err(error) = accounts::remember(&state.account, &profile) {
            diagnostics::record(format!("accounts: not listed: {error}"));
        }
        listed = Some(profile);
    };
    list(state.read(cx));
    cx.observe(state, move |state, cx| list(state.read(cx)))
        .detach();
    let account = state.read(cx).account.clone();
    cx.on_app_quit(move |_| {
        accounts::went_offline(&account);
        async {}
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use super::{AccountOpener, Prepared, RunningSessions};
    use crate::Arguments;
    use store::account::Account;

    #[test]
    fn a_second_demo_account_opens_with_its_own_chats() {
        let arguments = Arguments {
            demo: true,
            ..Arguments::default()
        };
        let opener = AccountOpener::new(&arguments, RunningSessions::default());
        let known = crate::demo::other_accounts(&Account::default());
        let Prepared::Session(client) = opener.prepare(known[0].account.clone()) else {
            panic!("the demo account opens");
        };
        let Prepared::Session(first) = opener.prepare(Account::default()) else {
            panic!("the demo account opens");
        };
        let chats = |prepared: &super::PreparedSession| {
            prepared.session.store.sidebar().unwrap().chats[0]
                .id
                .clone()
        };
        assert_ne!(chats(&client), chats(&first));
    }
}
