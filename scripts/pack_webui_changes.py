"""Reproducible packer for SelenCode v0.5.77 Run Changes panel into assets/webui-spa.bin.

- Preserves every existing SvelteKit SPA asset in `assets/webui-spa.bin`
- Embeds `/_app/selen-changes.css` and `/_app/selen-changes.js` from `assets/web/`
- Links them cleanly from `/index.html`
- Injects minimal, idempotent `selen:run-changes` CustomEvent dispatches in `/_app/immutable/nodes/2.CsDuP7Aq.js`
"""

import gzip
import pathlib
import struct
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
BIN_PATH = REPO / "assets" / "webui-spa.bin"
CSS_SRC = REPO / "assets" / "web" / "selen-changes.css"
JS_SRC = REPO / "assets" / "web" / "selen-changes.js"


def unpack_spa(blob: bytes) -> dict[str, bytes]:
    raw = gzip.decompress(blob)
    pos = 0
    files: dict[str, bytes] = {}
    while pos + 4 <= len(raw):
        plen = struct.unpack_from("<I", raw, pos)[0]
        pos += 4
        path = raw[pos : pos + plen].decode("utf-8")
        pos += plen
        dlen = struct.unpack_from("<I", raw, pos)[0]
        pos += 4
        data = raw[pos : pos + dlen]
        pos += dlen
        files[path] = data
    return files


def pack_spa(files: dict[str, bytes]) -> bytes:
    buf = bytearray()
    for path in sorted(files.keys()):
        pb = path.encode("utf-8")
        db = files[path]
        buf.extend(struct.pack("<I", len(pb)))
        buf.extend(pb)
        buf.extend(struct.pack("<I", len(db)))
        buf.extend(db)
    return gzip.compress(bytes(buf), compresslevel=9)


def inject_once(src: str, marker: str, target: str, replacement: str, label: str) -> str:
    if marker in src:
        return src
    if target not in src:
        raise RuntimeError(f"Target not found for {label}: {target!r}")
    return src.replace(target, replacement, 1)


def main() -> int:
    files = unpack_spa(BIN_PATH.read_bytes())

    # 1. Embed Moonlit changes CSS & JS
    files["/_app/selen-changes.css"] = CSS_SRC.read_bytes()
    files["/_app/selen-changes.js"] = JS_SRC.read_bytes()

    # 2. Link CSS & JS cleanly in /index.html (idempotent)
    idx = files["/index.html"].decode("utf-8")
    link_tag = '<link rel="stylesheet" href="/_app/selen-changes.css" />'
    script_tag = '<script defer src="/_app/selen-changes.js"></script>'
    if link_tag not in idx:
        idx = inject_once(
            idx,
            "/_app/selen-changes.css",
            "</head>",
            f"\t\t{link_tag}\n\t\t{script_tag}\n\t</head>",
            "index.html head tags",
        )
    files["/index.html"] = idx.encode("utf-8")

    # 3. Inject 4 minimal, idempotent CustomEvent IIFE expressions in nodes/2.CsDuP7Aq.js
    node_key = "/_app/immutable/nodes/2.CsDuP7Aq.js"
    js = files[node_key].decode("utf-8")

    def emit_iife(payload_expr: str) -> str:
        return (
            f'(()=>{{const __d={payload_expr};'
            'window.__selenLastRunChangesEvent=__d;'
            'window.dispatchEvent(new CustomEvent("selen:run-changes",{detail:__d}));})()'
        )

    # Hook A: SSE done event
    js = inject_once(
        js,
        'type:"done",runChanges',
        'else if(p.type==="done"){',
        'else if(p.type==="done"){'
        + emit_iife('{type:"done",runChanges:p.runChanges||null}')
        + ';',
        "SSE done hook",
    )

    # Hook B: existing session loaded (/api/sessions/:id)
    js = inject_once(
        js,
        'type:"session",runs:Array.isArray(O.session',
        'd(S,O.session,!0)',
        'd(S,O.session,!0),'
        + emit_iife('{type:"session",runs:Array.isArray(O.session?.runChanges)?O.session.runChanges:[]}'),
        "session load hook",
    )

    # Hook C: new session created (/api/sessions/new)
    js = inject_once(
        js,
        'type:"clear"',
        'O.ok&&z.session?d(S,z.session,!0):d(S,Ln(w),!0)',
        '(O.ok&&z.session?d(S,z.session,!0):d(S,Ln(w),!0)),'
        + emit_iife('{type:"clear"}'),
        "new session clear hook",
    )

    # Hook D: initialSession hydration on reload/reattach
    js = inject_once(
        js,
        'type:"session",runs:Array.isArray(sj.session',
        'if(sj&&sj.session)initialSession=sj.session',
        'if(sj&&sj.session){initialSession=sj.session;'
        + emit_iife('{type:"session",runs:Array.isArray(sj.session?.runChanges)?sj.session.runChanges:[]}')
        + '}',
        "initialSession hydration hook",
    )

    files[node_key] = js.encode("utf-8")

    packed = pack_spa(files)
    BIN_PATH.write_bytes(packed)
    print(f"Packed {len(files)} files into {BIN_PATH} ({len(packed)} bytes)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
