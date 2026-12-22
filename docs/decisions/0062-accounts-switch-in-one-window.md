---
status: proposed
date: 2026-12-22
superseded-by:
---

# ADR 0062: Accounts switch in one window

## Context

ADR 0030 ran every account in a process of its own. Picking an account in the menu opened a second app window with a cold start. Guest orgs already switch in place (ADR 0041). The user wants the same for accounts, fast, and still wants two windows side by side when they ask for them.

## Decision

- One process loads every signed-in account. Each keeps its own data folder, cache, sign-in browser and sync, as in ADR 0030. `LoadedOrgs` holds them, and the window swaps the shown account's views.
- The other accounts load shortly after the start and their views are built ahead. They keep syncing, ring and show toasts. A toast of another account names its address and a click shows that account.
- The account the process started with is loaded first and stays. App settings live in its cache. The next start shows the account the main window showed last.
- An account that only syncs in the background does not open a sign-in window by itself (Linux and macOS). The window waits until the user goes to the account.
- "New window" opens another window on the same account or on another one. Its state is a mirror: it shares the cache and the sync, and has its own open chat and tab. What must happen once per account, such as resending the outbox or notifying, stays with the first state.
- The process answers launches for every account it runs. If another process runs an account already, the menu brings that process forward instead.
- A switch is a short fade of the chat list and the page. The new account's views are drawn whole under the old ones; the title bar, the rail, the list and chat headers and the message box change at once, so what both accounts show in the same place does not flicker. There is no fade with reduced motion.

This replaces the "one process per account" part of ADR 0030. `--account <name>` still works and shows that account.

## Consequences

- Each signed-in account runs its own sign-in browser from the start on, which costs memory.
- Signing out, and a session that has to start over while its sync runs, restart the whole app.
- One call at a time across all accounts. Meeting reminders of two accounts show one account after the other; a ringing call goes first.
- Extra windows are not reopened after a restart.
- Not tested on Windows or Linux.
