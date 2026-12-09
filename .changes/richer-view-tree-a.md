---
workspace: minor
---
View trees (ADR 0042, phase A): every node takes `id`, `tone`, `tooltip`, `disabled`, `confirm` and a `fallback`; form fields are typed (text, multiline, number, toggle, select, secret, path; placeholder, help, required, error; `submit_on: change`); buttons, toolbar items and entries can `open` a file, session, view, url, or insert/copy text. The GUI and TUI draw them, and one text renderer (`pdh_client::view_text`) is shared.
