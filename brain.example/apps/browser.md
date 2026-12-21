---
macos_bundle_ids: ["com.google.Chrome", "company.thebrowser.Browser", "com.brave.Browser", "com.apple.Safari", "org.mozilla.firefox"]
linux_classes: ["chromium", "google-chrome", "brave-browser", "firefox"]
---
# Browser Notes

- Use `cmd+l` (macOS) or `ctrl+l` (Linux) to focus the address bar, `cmd+t` / `ctrl+t` for a new tab, and `cmd+w` / `ctrl+w` to close the active tab.
- For selecting multiple checkboxes or clicking labeled controls on web pages, prefer `ui_elements` + batched `ui_act` (or `cua_browser` when Cua Driver is installed) over raw coordinate clicking.
