# MIM (Minecraft Installation Manager)

A desktop app (Tauri + React + TypeScript) for managing Minecraft
installations, and for sharing worlds, packs, and configs between them.

The original project folder was created on July 6, 2026 at 9:10:43 PM EDT, according to its macOS filesystem creation timestamp.

## Setup

Requirements: [Bun](https://bun.sh), a Rust toolchain, and the
[Tauri prerequisites](https://tauri.app/start/prerequisites/) for your OS.

```sh
bun install
bun run dev:sample   # the desktop app on a disposable sample Minecraft folder
bun run tauri dev    # the desktop app on your real Minecraft folder
bun run check        # comparison checks, TypeScript build, Rust tests
```

`bun run dev` starts the frontend alone, without the Tauri backend.

See [AGENTS.md](AGENTS.md) for how to check changes.
