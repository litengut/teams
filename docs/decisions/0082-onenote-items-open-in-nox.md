---
status: proposed
date: 2026-12-23
superseded-by:
---

# ADR 0082: OneNote items open in Nox when it is installed

## Context

Teams opens OneNote links, files, channel tabs and assignment pages in its own viewer or the browser. Nox syncs OneNote notebooks from SharePoint and opens a page through `nox://onenote/open`. Someone who installed Nox wants to read their notes there. The options were a setting, an extra "Open in Nox" action, or using Nox whenever the system has a handler for `nox://`.

## Decision

A click on a OneNote item opens Nox when a handler for `nox://` is installed and the item says which page, section or notebook it is. This replaces a click path of the Teams web client, which `GUARDRAILS.md` otherwise forbids, so it is a named deviation.

Everything else opens as before: a bare sharing link (`/:o:/…`) with no file name beside it, links on onenote.com without a page id, personal OneDrive, "Open in browser", and files that are already downloaded.

## Consequences

Without Nox nothing changes. With Nox there is no switch in the settings: uninstalling Nox, or removing its `nox://` handler, brings the browser back. When Nox cannot open the item, Nox offers the browser, because Rusty Teams does not learn how the handoff ended. On Linux the handler is looked up in the background, so a click right after installing Nox can still open the browser once.
