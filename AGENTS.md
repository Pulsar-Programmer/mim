# MIM development

When working on main, commit directly on main.

## Checks

Run `bun run check` before handing off. It runs the comparison assertions
(`scripts/check_compare.ts`), the TypeScript build, and the Rust tests. CI runs
the same command.

Rust tests never touch the real Minecraft folder. A test that calls a command
using `mc_dir()` sets `TEST_MC_DIR` to its own temp root first; without it the
test panics.

## Check UI changes with sample data

Run `bun run dev:sample` from the repo root. It recreates the disposable
`sample-minecraft/` fixture and launches Tauri with that directory as its
Minecraft root. Keep sample changes disposable and use this launch for checks
that edit, move, link, or delete Minecraft files.

The plain `bun run dev` command (and the Claude `mim-ui` launcher) starts Vite
only. Screens that load data through Tauri commands need the desktop app.

Only launch or control the desktop app when the current task allows it.

Named fixtures in the sample data:

- **Populated comparison:** Link Existing → pick *Hypixel 1.21.10* and
  *Create Modpack* → Compare. Their mod configs match, differ, and clash.
- **Long diffs:** the same comparison at the minimum window size, 860 × 580.
- **Fresh Shared:** before anything is added, Shared offers `resourcepacks`,
  `saves`, `screenshots`, `options.txt`, and `servers.dat`.

What to check:

- Open the changed screen in the sample app. Check populated and empty states
  where relevant, plus any loading, error, or busy state the change touches.
- For layout or styling changes, check light and dark themes and resize to the
  configured minimum window size (860 × 580).
- For dialogs and drawers, check keyboard focus, Escape, and focus return to
  the opener. Exercise nested dialogs and busy dismissal guards when affected.
  Dialogs use `Modal` (`src/Modal.tsx`); pass `locked` while saving.
- In your handoff, say which flows you exercised in Tauri and which remain
  unverified.
