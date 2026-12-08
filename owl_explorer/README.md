# Owl Explorer v2

A MongoDB Compass-inspired database explorer for **OwlDB**, built directly against the current `owl-server` HTTP v1 API (`/v1/health`, `/v1/catalogue`, `/v1/query`, `/v1/check`, `/v1/insert`, `/v1/script`, `/v1/backups`).

## Features

- **Multi-connection sidebar** with per-connection color themes (Emerald, Crimson, Amber, Sky, Violet, Slate), live health status, and collection row counts.
- **Database overview** with sortable collections table, schema creation (`POST /v1/script`), and online backups (`POST /v1/backups`).
- **Documents explorer** with OQL filter bar, live `/v1/check` validation, sorting, pagination, List / JSON / Table views, clickable `Ref(...)` links, human-readable `DateTime` formatting, inline edit (`update`), clone, insert (`+ ADD DATA`), delete, and JSON/CSV export.
- **Schema, Relationships & Indexes** tabs powered directly by `/v1/catalogue`.
- **OQL Shell** (`⌘J` drawer or dedicated tab) supporting `/v1/query` (with `$params`), `/v1/script`, `/v1/check`, and saved queries (`My Queries`).
- **Zero-CORS proxy** (`/_owl_proxy/*`) built into both Vite dev and `server.mjs`, so you can connect to any local or remote `owl-server`.

## Run

```bash
cd /Users/timiadesina/Documents/owl/owl_explorer
npm install
npm run build
npm run start
```

Open **http://127.0.0.1:4000** (or `npm run dev` for hot reload on port `4000`).

The server listens on 127.0.0.1. Its proxy sends a request wherever the page asks, so it refuses to listen on another address (`HOST`) unless `OWL_EXPLORER_ALLOW_REMOTE=1` is set.
