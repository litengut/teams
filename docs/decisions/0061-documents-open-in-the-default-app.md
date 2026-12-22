---
status: proposed
date: 2026-12-22
superseded-by:
---

# ADR 0061: Documents open in the system's default app

## Context

A click on a PDF, Word, Excel or PowerPoint file in a chat opened its web version in the browser. The user wants the program the system has set for that file type.

## Decision

A click downloads the file like the Download button does and opens the copy with the system default app. A second click reopens that copy while the conversation view is open. The copy is marked as downloaded from the internet, so the system and Office apply their protections. Only a fixed list of extensions opens by itself. Macro formats such as `.docm` do not. When the download fails, a notice offers the browser.

## Consequences

This differs from the Teams web client. Edits stay in the local copy and do not reach the shared file. Changes others make after the download show only after a new download. Office's own links (`ms-word:ofe|u|…`) would edit the shared file, but they need Office and ignore the default app.
