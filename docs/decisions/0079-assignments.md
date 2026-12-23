---
status: proposed
date: 2026-12-21
superseded-by:
---

# ADR 0079 — Preload assignments and attach student work in Rusty Teams

## Context

The Teams Education app lists class work across teams. The [Graph user assignments list](https://learn.microsoft.com/en-us/graph/api/educationuser-list-assignments?view=graph-rest-1.0) omits instructions and web links. The Teams service applies submission and grading filters that the Graph list cannot express.

## Decision

Use the Teams Assignments service for class discovery and the lists in the app bar and class channels. Use each class's role to choose teacher or student tabs. Keep the last successful roster in the account store. On work and school accounts, keep the page accessible while discovery is unresolved. Hide it after an empty roster if no channel carries the Assignments tab.

Preload the first tab after class discovery and load remaining tabs one at a time after a successful response. Keep lists in memory for two minutes per view, invalidating them when the role, class or session changes. Preload details for the first six items on each tab, starting with the selected tab, then, while the page is open, up to 40 items of that tab. Limit background reads to two at a time and pause after three consecutive failures. Keep a list on screen when its refresh fails or the connection drops. Show cached instructions and the student's submission immediately on open, reusing an in-flight request or refreshing in the background. Download file contents only on demand.

Attach files through the existing Graph drive uploader using the folder Teams gives the submission. Register each uploaded file in Teams. Only the separate Turn in action submits the work. Uploads and turn-in continue after the user leaves the assignment. When the answer to a write is lost, read the submission before reporting a failure.

Treat Graph drive item URLs as authenticated file references. Download a fresh copy under its drive filename without replacing existing files. Open common documents in the system default app and reveal other types in the file manager. Edits to the downloaded copy stay local. For OneNote pages, prefer the registered macOS handler and fall back to the page's web link. The OneNote badge comes from the [Microsoft Office file type icons](https://res.cdn.office.net/files/fabric-cdn-prod_20230815.002/assets/item-types/32/one.svg).

The service has a token of its own. A working chat connection does not prove that it can be had, so a sign-in started from Assignments keeps its window open until Teams web gets that token. The lists that failed then load again; an upload or turn-in waits for the user. A scope Teams web has no grant for is not a sign-in problem: the file opens in the browser instead. OneNote pages are read with `Notes.ReadWrite.All`, because the Teams web client is granted that scope and not `Notes.Read.All` ([ROADtools first-party scope list](https://github.com/dirkjanm/ROADtools/blob/master/roadtx/roadtools/roadtx/firstpartyscopes.json)).

## Consequences

A list shows at most 200 items. The service is undocumented. Its filters and headers may change. The app bar can show Assignments on a work account until discovery finishes. This fork makes an exception to the roadmap's exclusion of personal apps. The view omits creation, class filtering and tips. Grading, group work and advanced editing still use Open in Teams. Uploads and turn-in are available for editable individual submissions.
