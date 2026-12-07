# Ohiyo Client

React 19 + TypeScript + Vite web app and Tauri 2 desktop shell for Ohiyo.

See the root [README.md](../README.md) for prerequisites and full-stack setup.

## Common scripts

Run from `client/` (requires Bun 1.4+ and Node 22.6+):

```bash
bun install --frozen-lockfile
bun run dev          # Vite dev server on http://localhost:1420
bun run lint         # ESLint (hooks + jsx-a11y)
bun run typecheck    # TypeScript check
bun run test:unit    # Node unit tests
bun run build        # Production bundle -> dist/
bun run tauri build  # Local desktop bundle
```
