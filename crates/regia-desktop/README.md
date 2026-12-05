# Desktop development

Install the watcher once with `cargo install --locked bacon`, then run `bacon desktop` from the repository root. Saving desktop, client or protocol source rebuilds and restarts the debug desktop. The desktop connects to the existing daemon through its default socket.

Edit `themes/regia.json` to change the light and dark colors or set `radius` and `radius.lg` on either theme. With `bacon desktop`, changes reload without restarting the application. Outside bacon, set `REGIA_THEMES_DIR` to a theme directory, or use `~/.config/regia/themes`. If that directory does not exist, the embedded themes are used. Invalid JSON is logged and the last active theme is kept.

Set `REGIA_THEME_MODE=light` or `REGIA_THEME_MODE=dark` to preview a mode without changing the desktop appearance. Without this override the application follows the system.
