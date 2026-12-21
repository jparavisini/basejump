---
name: cua-driver
description: Background desktop and CDP browser automation via Cua Driver (`cua_apps`, `cua_computer`, `cua_browser`) on macOS and Linux.
---
# Cua Driver Workflow

When `cua_apps`, `cua_computer`, and `cua_browser` are available:
1. Call `cua_apps(select="<App Name>")` (or `cua_apps()` to list open windows) to bind a target window without stealing the user's focus or mouse cursor.
2. Call `cua_computer(actions=[{"type": "screenshot"}])` or inspect controls, then batch up to 12 actions (`click`, `set`, `keys`, `scroll`, `wait`) in one `cua_computer` call.
3. For complex web apps, use `cua_browser` (`browser_prepare`, `get_browser_state`, `browser_click`, `browser_type`, `browser_select`) to operate on the DOM directly.
4. Destructive actions, external message sends, and financial submissions remain confirmation-gated by the harness.
