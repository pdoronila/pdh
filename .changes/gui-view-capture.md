---
workspace: minor
---
The GUI captures views for previews (ADR 0042): it serves `ui.capture`, drawing the requested tree in a brief borderless window and answering with its PNG, so `pdh ui preview <dir> --png out.png` and Creator's `plugin_preview` get an image while the GUI runs (an app's own window: no Screen Recording permission).
A captured view is as tall as it draws (up to 4000 points): the GUI captures a long view a window-height at a time and stitches the slices; the window's rounded corners come out as background.
