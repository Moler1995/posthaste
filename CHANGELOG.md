# Changelog

All notable changes to Posthaste are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.3.0] - 2027-01-01

### Added

- Verified in-app updates for Windows and macOS: a signed update manifest,
  scheduled and manual checks, an **Updates** settings section, and a Help menu
  **Check for Updates…** action. Updates download with size and digest checks,
  verify the manifest signature, and stage the new build for restart; portable
  and installed Windows copies plus macOS app bundles are handled separately.
- Reveal Active Request navigation: opening or switching to a saved request
  expands its collection and ancestor folders, scrolls its sidebar row into
  view, and keeps its tab chip visible even when the already-active request is
  clicked again. **Ctrl/Cmd+Shift+R** re-reveals the active request in both
  surfaces without changing keyboard focus, including under an active search.
- Sidebar hierarchy refinement: compact list and field type roles, shared
  content and action rails, fixed trailing method/count columns, stable history
  rows, and a 248 px minimum sidebar width.

### Changed

- Upgraded non-GPUI dependencies, including `base64` 0.23, `dirs` 7, and
  `webpki-roots` 1.0, and refreshed compatible transitive packages while
  keeping `gpui` pinned at 0.2.2.

### Fixed

- Variable hover cards no longer clip long values to a short prefix.
- A single-item sidebar selection anchor no longer paints as a bulk-selection
  highlight alongside the active request row.
- Portable Windows update archives are extracted into a created staging
  directory with explicit error reporting.

## [0.2.0] - 2026-12-17

### Added

- Collections sidebar multi-selection: Ctrl/Cmd+click toggles saved requests
  and folders, Shift+click replaces the selection with the visible range,
  Ctrl+Shift+click adds that range, and the set stays session-only, prunes
  rows hidden by collapse or search, and clears on blank-space click or
  Escape when no overlay is open.
- Bulk row actions: right-clicking a multi-row selection opens a menu with
  **Move N items…** and **Delete N items…**. The move picker excludes selected
  folders and their subtrees, marks current parents, and reports moved and
  failed counts; bulk delete states the normalized folder, request, collection,
  and open-tab scope before confirming.
- Multi-item drag with a selected-row count in the drag ghost, neutral
  bulk-row styling with a trailing check mark, and a 24 px selection count
  strip above the history band.
- English and Simplified Chinese labels for the bulk selection and actions.

### Fixed

- Selecting a saved request whose stored folder id names a missing folder
  re-roots it at the collection root in memory, reports a storage issue, and
  leaves the request file untouched.
- Cascade folder deletion sweeps undecodable request documents that reference
  a removed folder, while leaving malformed files and documents outside the
  deleted subtree untouched.

## [0.1.1] - 2026-12-13

### Changed

- Updated `cookie` from 0.18.2 to 0.18.4 for the private-cookie nonce advisory.
- Release notes now substitute the tagged version into the download names.

### Fixed

- Windows and Linux Clippy runs no longer fail on the macOS-only app menu list;
  the menu is stored on every platform and rendered only on macOS.
- Release and platform docs now describe the unsigned macOS universal build,
  the Linux source-build status, and the Xcode Metal toolchain prerequisite.

### Added

- A README screenshot of the request editor beside a formatted JSON response.

## [0.1.0] - 2026-12-13

### Added

- The WebSocket composer's **Text** and **Base64** controls convert the field in
  place: selecting **Base64** encodes content that is not already standard
  Base64, and selecting **Text** decodes valid Base64 back to UTF-8 text, while
  content that is not Base64 switches literally. A switch is one undoable edit,
  never sends, and stays available while the session is closed; valid Base64
  that decodes to bytes other than UTF-8 is reported inline and keeps the
  Base64 mode.
- The WebSocket composer previews the frame it would send between the field and
  the mode controls: a **Text frame** or **Binary frame** chip, the wire byte
  count (the decoded size for a binary frame), and the first line of the
  content. An empty field previews a zero-byte frame. Invalid Base64 shows
  **Cannot send** with the reason, forms no frame, and makes Send unavailable
  before it is clicked. Clicking the preview expands it to the frame's exact
  bytes in **Text**, **Base64**, or **Hex**, defaulting to **Text** for a text
  frame and **Hex** for a binary one; the chosen view survives collapsing and
  a mode switch restores the default. The expanded bytes float above the
  composer without changing its height, so expanding or collapsing the
  preview, switching its representation, showing an inline error, or closing
  the session never move the field, the preview row, or the controls. The
  preview follows edits live and never changes the field or sends.
- Each expanded received WebSocket frame offers its retained payload as
  **Text** and **Base64**, with **Hex** added for a binary frame and
  **Decoded** added when the retained payload is standard Base64 that decodes
  to UTF-8. A text frame still opens on **Text** and a binary frame on
  **Hex**; the chosen representation belongs to that frame for the session,
  survives collapsing and reopening the row, and **Copy payload** copies it.
  Switching the representation clears that frame's selection and returns its
  scroll to the top without touching other frames, and a truncated frame's
  views cover only the retained prefix.
- The workspace structure follows the files on disk without a relaunch: when
  the window becomes active again, a collection directory or request file that
  was added, removed, or renamed outside the app is adopted by the sidebar.
  Open tabs keep their drafts; a tab whose request disappeared becomes an
  unsaved draft, and a request that still exists stays attached even when its
  collection was renamed. The workspace menu's new **Reload Workspace** action
  reads the structure on demand, including edits to a request document's
  contents; a failed read keeps the current sidebar and reports the workspace
  by name. Reloading never rewrites `workspace.json`, collection documents,
  request documents, or environment documents.
- A JSON scalar in the response tree, a selected passage of the Pretty or Raw
  body, a response header, or a WebSocket handshake header can be saved as a
  variable: the card's **Save to** selector offers the workspace defaults and
  every environment, starting on the active environment (or the defaults with
  none active); choosing another target affects only that save and does not
  change the active environment. A new name is created, an existing name shows
  a **Replace the existing value** opt-in that must be checked before Save is
  available, and a name marked private stays private. The request text is never
  changed or given a placeholder. A scalar row's `+` control, a response or
  handshake header row's `+` control, and the body's right-click **Save as
  variable…** open a card for the name and value; Save confirms with a check
  and a brief pill naming where the value landed. While a name is typed, the
  card suggests existing names from the selected target and, for an
  environment, from the workspace defaults as well, each labelled with the
  scope that defines it; choosing one with the arrow keys and Enter or a click
  fills the name without saving.
- A reopened saved request presents the response or history entry its tab was
  showing when it was closed — in the same run and across a restart. A response
  the tab's own send completed returns as the completed response, without a
  history banner; a selected entry returns marked in History with its stored
  result, including a failure message; a deleted entry leaves an empty response
  pane with the remembered sections and view applied; failed and cancelled
  sends are not remembered, and a request already open keeps its live response.
- A saved request reopens on the request section, response section, and body
  view it was last left on — when its tab is closed and the request is opened
  again, and across a restart. A request that has never been opened still
  starts on Params and Body, and a WebSocket draft never opens on Body.
- A request can carry a **Description**: a plain-text tab after Options for
  HTTP and WebSocket drafts, stored with the request and never sent. It keeps
  line breaks, treats `{{name}}` literally, and is left out of the file when
  empty, so existing requests stay unchanged. The tab offers **Edit** and
  **Read** modes and opens in Read, showing the stored prose without the
  editor, with its line breaks kept and its own scrolling; the mode belongs to
  the open tab and is not saved. Read-mode text is selectable with the pointer
  and keyboard — drag, double click, triple click, and Shift-click — and
  Ctrl+A selects the whole description while Ctrl+C copies the selection or,
  with nothing selected, the whole description, without editing the request.
  Right-clicking the Read text opens a menu with Copy selection (while text is
  selected), Copy description, and Select all.
- The sidebar is resizable by dragging the 8 px channel between it and the
  request pane: 272 px by default, 220 px at its narrowest, and no wider than
  the window leaves room for both panes (at most 480 px). The width is
  remembered with the window layout and re-clamped when the window narrows; the
  cURL import panel and the move picker shrink to fit a narrow sidebar.
- A request name row above the URL shows the active request's full name and
  renames it in place from its pencil or the name itself: Enter saves, Escape
  cancels, and clicking away also saves. A saved request's rename is written
  through the workspace; a draft's rename stays in memory until it is saved.
- A request keeps one body draft per type: switching between None, JSON, Text,
  Form, Multipart, and File no longer discards the text, rows, or file
  selection of the type being left, so switching back — including after
  saving, closing the tab, reopening the request, and restarting the app —
  restores it. Only the active type is sent, and a request saved before this
  behavior opens with its inactive types empty.
- Every response header row offers a **+** control that saves that header's
  name and value as a variable through the same card as a tree row, with the
  target scopes, name suggestions, and replace opt-in unchanged. The control is
  available while the response is still streaming, and the request text is
  never changed.

### Changed

- A remembered body view applies only to the first response a reopened request
  presents — the remembered response or history entry, when one is restored —
  and only when that body offers the view; every later response starts on its
  own default, so a view chosen for one payload never hides the next.
- The restore action is now an undo icon in the request name row, next to the
  name and pencil, instead of a text button sharing the section-tab row. At a
  narrow request pane the six tabs left the confirmation no room, so the
  question truncated and the buttons read as part of the tab group. The section
  row now holds only the tabs; starting a rename dismisses an open
  confirmation.
- The sidebar brand mark is drawn at 18 px from a cleaned small-size seal cut,
  so its rim no longer collapses into dark notches.
- The taskbar and Explorer icon uses the same cleaned cut below 128 px and is
  enlarged about 8% in its frame, so the wax reads at the same weight as its
  neighbours.
- Request tab chips are narrower (88–180 px), so more tabs fit before the strip
  overflows; the request name row now carries the full name.

### Fixed

- Event-stream comment lines such as `:hb` now appear in the **Frames** view
  instead of being dropped: each comment keeps its own row, a block of only
  comments becomes a frame, and comments show in both the compact and expanded
  forms without contributing to the payload.
- Clipped single-line labels reveal their full text in a hover tooltip again:
  request tab titles, welcome-screen recent names and history URLs, and the
  other shared clipped labels no longer stay silent when a row cuts them off.
- The Save as variable card's name suggestions take the highlighted name with
  Tab as well as Enter, and choosing a suggestion closes the list immediately,
  even when the chosen name is still a prefix of other suggestions.

## [0.1.0] - 2026-12-08

### Added

- Real HTTP execution with reqwest and rustls: configurable timeout, redirect
  limit, cancellation, and a bounded response body.
- An editable request pane: method, URL, headers, query parameters, form rows,
  timeout, and none / JSON / text / form bodies with inline validation.
- File and multipart file bodies: a picked file is recorded by its path — an
  absolute path when it lives outside the workspace, a workspace-relative one
  when it lives inside — and sent as the whole body or as form parts.
- A response viewer with status, timing, size, a header table with per-row
  copy, a collapsible JSON tree, raw text, and a Cookies tab.
- Binary responses: bytes are counted but never decoded, and the response can
  be saved to disk unchanged (a truncated body saves only its retained
  prefix).
- Plain-JSON workspace storage with atomic writes, per-workspace collections,
  requests, environments, and workspace default variables.
- Actionable storage reports: dismiss a report for the session and delete a
  preserved damaged document after an inline confirmation.
- `{{variable}}` substitution from workspace defaults and the active
  environment, with completion, missing-variable marks, and in-place
  assignment.
- Request history kept outside the workspace with replay into an unsaved
  draft, response bodies capped at 512 KiB, and sensitive headers redacted.
- A shared cookie jar: automatic capture and attach, a dialog to inspect, add,
  remove, and clear cookies, and one persisted jar per workspace.
- Session restore: the next launch returns the open tabs with their drafts and
  presented responses.
- An in-app title bar with workspace switching, recent workspaces, and the
  settings control.
- WebSocket tabs: handshake with headers, cookies, and subprotocols, a frame
  log with expandable payloads and selection, a text or Base64 composer, and
  one history entry per session.
- Posthaste bundle import/export, cURL text import, and Postman Collection v2.0
  and v2.1 import/export.
- An interface language setting (English and 简体中文), dark/light/system
  themes, wrapping, and numeric limits in a settings dialog.
- A per-user Windows installer,
  `posthaste-<version>-windows-x86_64-setup.exe`: it installs under
  `%LOCALAPPDATA%\Programs\Posthaste` without administrator rights, adds a
  Start Menu shortcut and one Add/Remove Programs entry, upgrades in place,
  supports `/S` silent install and uninstall, and removes only its own files,
  shortcut, and registry entry, leaving workspace and machine-local data
  untouched. Releases now publish a `SHA256SUMS` covering both the portable zip
  and the installer.

### Changed

- **First public release.** The product, executable, Windows version resource,
  application icon, and packages carry the Posthaste name. Pre-release builds
  under an earlier name are not compatible: per-user data, environment
  variables, bundles, and temporary files use the `Posthaste` names only.
- Workspace documents are UTF-8 JSON with LF line endings, so a shared
  checkout stays clean across platforms.
- History and session files moved outside the workspace directory; older
  in-workspace history is migrated on first load.
- The window frame is drawn in-app on Windows, with working hit testing and
  resize cursors on every edge and corner.
- A WebSocket frame's age in the frame log reads as `m:ss` after the first
  minute instead of seconds with decimals, and no longer wraps.
- Storage reports for damaged documents and failed writes float over the
  bottom-right corner like an import result instead of taking a band in the
  sidebar. They stay until dismissed, keep the Delete file action for preserved
  damaged documents, and stack with an import or export notice.
- History load, write, prune, delete, and clear failures float over the
  bottom-right corner like storage reports, name each unreadable file, follow
  the interface language, and clear with one Dismiss for the session. The
  History section keeps only its entries and its empty or no-match state, so a
  report no longer disappears with the collapsed section.
- A failed workspace action is reported as a floating warning card in the
  bottom-right column instead of a band between the History section and the
  environment control, so it no longer takes space from the sidebar. A notice
  raised while the application runs still expires on its own; a startup notice
  about an unavailable remembered workspace stays until dismissed.
- The shared notice's Dismiss control now follows the interface language.

### Fixed

- A save from the **Save request** dialog that could not be written now reports
  the reason inside the dialog, instead of leaving it open with only the
  status bar explaining what happened behind the modal dimmer. The dialog
  keeps the draft, the entered name, and the destination so the save can be
  retried.
- On a fresh workspace with no Recent section, the welcome block is vertically
  centered in the panel instead of sitting near its top; when Recent is present
  the cover-sheet layout is unchanged.
- A damaged root `workspace.json` is preserved as
  `workspace.json.corrupt-<timestamp>` instead of being overwritten, and a
  default workspace opens in its place; if the file cannot be moved aside, it is
  left untouched and the error names it.
- Saving now reports every document that could not be written, by path, instead
  of reporting success with an always-empty failure list; the change stays in
  memory and the next save retries it.
- Error surfaces that stayed English after the language switch now follow it:
  duplicate, empty, and workspace-name validation messages, save-status and
  storage-report sentences, and import and move outcomes. A storage or system
  detail keeps its own text inside the translated sentence.
- Send and other Enter-triggered actions no longer fire while a Windows IME
  composition is active.
- Interface and code text use font families the host actually has installed,
  chosen at startup. Before, Linux and macOS asked for families that do not
  exist there, and a host with only a minimal font set could not start at all.

[Unreleased]: https://github.com/Moler1995/posthaste/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/Moler1995/posthaste/releases/tag/v0.1.0
