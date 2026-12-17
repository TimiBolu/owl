# OQL for Zed

Highlighting, diagnostics, hover, completion, an outline and the shape of
each query's rows, for `.oql` files.

## Install

1. Build the server and put it on the path:

   ```bash
   cargo install --path apps/oql-lsp
   ```

2. In Zed, run `zed: install dev extension` and choose `editors/zed-oql`.

3. Settings, for colours that come from the server and for the row shapes
   shown after each query:

   ```json
   {
     "languages": {
       "OQL": {
         "semantic_tokens": "full",
         "inlay_hints": { "enabled": true }
       }
     }
   }
   ```

## What it does

- **Diagnostics** are the engine's own checks (`assist::check`), so a
  misspelt field, an unknown collection or a comparison that can never be
  true is underlined with the name that was probably meant.
- **The schema** comes from the `schema` and `fn` statements in the `.oql`
  files of the project. No server has to be running.
- **After each query**, an inlay hint shows the fields of the rows it
  gives (`→ id: String, buyer: String · one row`).
- **Hover** shows a collection's schema, a field's type, or a query's rows
  and parameters. **Completion** after a `.` follows references:
  `.buyer.` offers the fields of `people`.
- **Outline** lists schemas, functions, bindings and queries (a
  `-- name: x` comment names one).

## Formatting

`editor: format` (or format on save) lays the file out: what fits in 100
columns stays on one line, the rest is broken at its brackets, at `&&` and
`||`, at `->`, and between the stages of a chain. Comments stay where they
were. A statement is only rewritten if the engine reads the new text as
exactly the same statement; one that does not parse is left alone.

```json
{ "languages": { "OQL": { "format_on_save": "on" } } }
```

The same formatter runs outside the editor:

```bash
oql-lsp format file.oql        # rewrite in place
oql-lsp format --check *.oql   # list files that would change, exit 1 if any
oql-lsp format -               # standard input to standard output
```
