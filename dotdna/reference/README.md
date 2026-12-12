# Python reference originals (vendored 2026-12-12)

`dotdna.py` (730 lines), `dot_auto.py`, `report_dot.py` — the user's original
Python implementation, attached after the v0.1 Rust scaffold was built from
the DOCX contract alone. Kept here as the client-compatibility reference:
the Rust server accepts the Python dashboard shapes (`{name, on, params}`
on `/api/control`, `{actor}` on `/api/unlock`) and returns Python dialect
keys (`trace`, `control`, `action`, `policy`, `agg`) **additively**
alongside the richer Rust fields.

These files are not built or run by the Rust crate. The Python server can
be run standalone for contract comparison:

```sh
python3 reference/dotdna.py --serve   # DOTDNA_HOST/PORT/TOKEN/DB env as documented in its header
```
