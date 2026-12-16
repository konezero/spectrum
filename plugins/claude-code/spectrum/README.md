# Spectrum for Claude Code

Lets Claude see the windows on your screen and explain things by drawing on them.

- **Spectrum MCP**: list windows, read them, take masked images of them. Clicking and typing are separate tools that stay off until you turn on *Let Claude click and type* in the plugin's options.
- **Spectrum Canvas**: a small app that lays a drawing layer over a window, with a chat and optional voice. Claude opens it when you ask to be shown something.
- **Skills**: `spectrum-draw` (explain by drawing), `spectrum-computer` (tasks in desktop apps), `spectrum-design-qa` (check an app against a design).

Try: "Draw on the screen where I change the font size in Notepad."

Windows 10/11 only for now. Masking of secrets in images is not a guarantee.

## Install from a checkout

The repository holds the plugin's text files. The programs are added by the packaging script, which builds a local marketplace and can install it:

```powershell
powershell -NoProfile -File scripts\package-claude-plugin.ps1 -Build -Install
```

Start a new Claude Code session afterwards. To remove it: `claude plugin uninstall spectrum@universe-spectrum-local`.

## License

[GNU Affero General Public License v3.0 only](LICENSE) (`AGPL-3.0-only`). Copyright (c) 2026 konezero.

이슈는 환영하지만 PR은 받지 않습니다. Issues are welcome; pull requests are not accepted.
