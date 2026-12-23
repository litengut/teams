//! The accounts signed in on this device, for the switcher in the account menu.
//!
//! Each account has its own data folder (ADR 0030); one process loads them all (ADR 0062). An
//! account leaves its name and address in that folder, so the others can list it without opening
//! its cache.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use store::account::Account;

pub const PROFILE_FILE: &str = "profile.json";

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub email: String,
    /// The status shown next to the picture; empty while the account is not running.
    #[serde(default)]
    pub presence: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownAccount {
    pub account: Account,
    pub profile: Profile,
}

fn path(account: &Account) -> Option<PathBuf> {
    account
        .data_local_dir()
        .map(|folder| folder.join(PROFILE_FILE))
}

fn profile(account: &Account) -> Option<Profile> {
    serde_json::from_slice(&std::fs::read(path(account)?).ok()?).ok()
}

/// Lists `account` for the others. A sign-out removes the file again.
pub fn remember(account: &Account, profile: &Profile) -> std::io::Result<()> {
    let path = path(account).ok_or_else(|| std::io::Error::other("no data folder"))?;
    std::fs::write(path, serde_json::to_vec_pretty(profile)?)
}

/// Takes the status away when `account` quits; it stays listed.
pub fn went_offline(account: &Account) {
    if let Some(mut profile) = profile(account) {
        profile.presence.clear();
        let _ = remember(account, &profile);
    }
}

/// The signed-in accounts besides `current`, the default one first.
pub fn others(current: &Account) -> Vec<KnownAccount> {
    let mut named = store::account::stored();
    named.sort_by(|first, second| first.name().cmp(&second.name()));
    std::iter::once(Account::default())
        .chain(named)
        .filter(|account| account != current)
        .filter_map(|account| {
            let profile = profile(&account)?;
            Some(KnownAccount { account, profile })
        })
        .collect()
}

/// A free place for one more account. One whose sign-in was never finished is used again.
pub fn unused(current: &Account) -> Account {
    first_unused(|account| account == current || profile(account).is_some())
}

fn first_unused(taken: impl Fn(&Account) -> bool) -> Account {
    std::iter::once(Account::default())
        .chain((2u32..).filter_map(|number| Account::named(&format!("account-{number}")).ok()))
        .find(|account| !taken(account))
        .unwrap_or_default()
}

/// Brings forward the other process that runs `account`, e.g. one started with `--account` by an
/// older version.
pub fn open(account: &Account) -> std::io::Result<()> {
    let mut child = std::process::Command::new(std::env::current_exe()?)
        .args(account.arguments())
        // Left over when this process is itself a restart; it would make the other wait for us.
        .env_remove(crate::updater::RELAUNCH_ENV)
        .spawn()?;
    // Collects a child that only passed the request on, so that it does not stay as a zombie.
    std::thread::spawn(move || child.wait());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_account_takes_the_first_free_place() {
        let named = |name: &str| Account::named(name).unwrap();
        assert_eq!(first_unused(|_| false), Account::default());
        assert_eq!(
            first_unused(|account| account.name().is_none()),
            named("account-2")
        );
        let taken = [Account::default(), named("account-2"), named("work")];
        assert_eq!(
            first_unused(|account| taken.contains(account)),
            named("account-3")
        );
    }
}
