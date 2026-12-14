# Super Prompt

Turn a rough, lazy prompt into a detailed expert prompt for Claude. A small Windows app built with Rust ([Tauri 2](https://tauri.app)).

- Type what you want the lazy way and press send. Super Prompt checks the web for the current best tools, writes the prompt, polishes it and scores it.
- **Quick feedback** mode tightens a message for a chat that's already going, without adding anything.
- Attach files, paste long text or set an "About you" profile for context.
- Runs in the tray. **Ctrl+Shift+Space** opens it from anywhere.

## Install

Download `Super-Prompt_x.y.z_x64-setup.exe` from [Releases](../../releases/latest) and run it. The app updates itself from new releases.

Connect Claude in **Settings**: use your Claude Pro or Max subscription through Claude Code (free with your plan; the app installs and signs it in for you), or paste an API key from [console.anthropic.com](https://console.anthropic.com/settings/keys), stored in Windows Credential Manager.

## Build

Needs Rust, Node.js and the Visual Studio C++ build tools.

```powershell
npm install
npx tauri build
```

## Release a new version

1. Bump `version` in `src-tauri/tauri.conf.json` and `src-tauri/Cargo.toml`.
2. Run `./release.ps1 -Notes "what changed"`. It builds and signs the installer, then publishes a GitHub release with `latest.json`, which installed copies check for updates.

Signing needs the private updater key at `%USERPROFILE%\.super-prompt\updater.key`. Never commit it.
