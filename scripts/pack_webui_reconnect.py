"""Reproducible patcher for SelenCode v0.5.82 WebUI resilient SSE auto-reattach.

Fixes the `selen web` bug where a transient network error (mobile Wi-Fi/4G switch,
tab sleep, reverse-proxy/Cloudflare SSE timeout, TCP reset) wiped the live streaming
answer and tool timeline instead of reattaching to `/api/runs/:id/stream` or hydrating
the finished answer from `/api/sessions/:id`.

- Idempotent: safe to re-run
- Validates patched ESM bundle syntax with `node --check` BEFORE writing `assets/webui-spa.bin`
"""

import gzip
import pathlib
import struct
import subprocess
import sys
import tempfile

REPO = pathlib.Path(__file__).resolve().parent.parent
BIN_PATH = REPO / "assets" / "webui-spa.bin"
NODE_KEY = "/_app/immutable/nodes/2.CsDuP7Aq.js"
MARKER = "/*__SELEN_RECONNECT_V0582__*/"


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


def replace_exact(src: str, target: str, replacement: str, label: str) -> str:
    if target not in src:
        raise RuntimeError(f"Target not found for {label}")
    if src.count(target) != 1:
        raise RuntimeError(f"Target matched {src.count(target)} times for {label}")
    return src.replace(target, replacement, 1)


def main() -> int:
    files = unpack_spa(BIN_PATH.read_bytes())
    js = files[NODE_KEY].decode("utf-8")

    if MARKER in js:
        print("Patch v0.5.82 already present in webui-spa.bin (idempotent skip).")
        return 0

    # 1. On `run_start` with `p.reattached`:
    #    - Reset live buffers right before replay frames arrive (prevents duplicated text/tools while
    #      avoiding blank-screen flicker during reconnect backoff).
    #    - Avoid duplicating long user prompts (>240 char preview truncation on server).
    old_run_start = (
        'p.reattached&&(d(Pe,!0),p.prompt&&p.prompt.trim())){const Z=a(S).messages[a(S).messages.length-1];'
        '(!Z||Z.role!=="user"||Z.content.trim()!==p.prompt.trim())&&d(S,{...a(S),messages:[...a(S).messages,'
        '{id:`user-reattach-${p.runId}`,role:"user",content:p.prompt.trim(),timestamp:p.startedAt||new Date().toISOString()}]},!0)}'
    )
    new_run_start = (
        'p.reattached&&(d(Pe,!0),d(ie,""),d(he,""),d(Ee,!0),d(W,[],!0),d(ae,[],!0),d(fe,[],!0),d(j,null),'
        'p.prompt&&p.prompt.trim())){const Z=a(S).messages[a(S).messages.length-1];'
        'const __pt=p.prompt.trim(),__zt=Z&&Z.content?Z.content.trim():"";'
        '(!Z||Z.role!=="user"||(__zt!==__pt&&!__zt.startsWith(__pt)))&&d(S,{...a(S),messages:[...a(S).messages,'
        '{id:`user-reattach-${p.runId}`,role:"user",content:__pt,timestamp:p.startedAt||new Date().toISOString()}]},!0)}'
    )
    js = replace_exact(js, old_run_start, new_run_start, "Ye run_start reattached reset")

    # 2. Replace bt() with resilient stream-drop & network-error auto-reattach + SQLite session hydration.
    old_bt = (
        'async function bt(p){var Se;const w=(p??a(xe)).trim(),L=p?[]:[...a(Be)];'
        'if(!w&&L.length===0||a(re)||a(ve))return;'
        'if(!p&&L.length===0&&w.startsWith("/")){await je(w);return}'
        'p||d(Be,[],!0);const O=w;d(j,null),d(ie,""),d(he,""),d(Ee,!0),d(W,[],!0),d(ae,[],!0),d(fe,[],!0),d(Pe,!1),d(ot,null),d(st,null),d(Rt,0),'
        'p||(d(xe,""),await sa(),Nn());'
        'const z=L.length>0?L.map(_e=>`[Lampiran: ${_e.name}]`).join("  "):"",Y=z?O?`${z}\n\n${O}`:z:O,'
        'K={id:`user-${Date.now()}`,role:"user",content:Y,timestamp:new Date().toISOString()},'
        'Z=a(S).id.startsWith("draft-");'
        'd(S,{...a(S),title:a(S).messages.length===0?(O||((Se=L[0])==null?void 0:Se.name)||"Lampiran").slice(0,56):a(S).title,'
        'updatedAt:new Date().toISOString(),messages:[...a(S).messages,K]},!0),await zt(),d(re,!0);'
        'const te=Date.now();qt(),Tt=setInterval(()=>{d(Rt,Date.now()-te)},120),_t=new AbortController;'
        'try{const _e=Z?a(h)||a(i).sandboxDir:a(S).cwd||a(h)||a(i).sandboxDir,'
        'Ge=await fetch("/api/chat/stream",{method:"POST",headers:{"Content-Type":"application/json"},signal:_t.signal,'
        'body:JSON.stringify({message:O,sessionId:Z?void 0:a(S).id,provider:a(Q)||a(i).activeProvider,model:a(G),cwd:_e,approvalMode:a(U),planMode:a(de),reasoningEffort:a(be)==="auto"?void 0:a(be),attachments:L.length>0?L:void 0})});'
        'if(!Ge.ok){const Re=await Ge.json().catch(()=>({}));throw new Error(Re.error||`Request failed (${Ge.status})`)}'
        'if(await ut(Ge,te),a(re)){if(a(ie).replace(/\\n*\\u2063\\n*/g,"\\n\\n").trim()){const Re=Ot([],a(ae));'
        'd(S,{...a(S),messages:[...a(S).messages,{id:`assistant-${Date.now()}`,role:"assistant",content:a(ie).replace(/\\n*\\u2063\\n*/g,"\\n\\n").trim(),'
        'timestamp:new Date().toISOString(),model:a(G),durationMs:Date.now()-te,toolEvents:a(W).length>0?[...a(W)]:void 0,'
        'improvements:Re.length>0?Re:void 0,files:a(fe).length>0?[...a(fe)]:void 0}],improvements:Ot(a(S).improvements,Re)},!0)}'
        'd(st,Date.now()-te),d(ie,""),d(he,""),d(Ee,!0),d(ae,[],!0),d(fe,[],!0),d(Pe,!1),d(re,!1),d(ee,null),qt(),await Lt()}}'
        'catch(_e){_e instanceof Error&&_e.name==="AbortError"?d(ce,[...a(ce).slice(-300),"[run] cancelled by user"],!0):'
        'd(j,_e instanceof Error?_e.message:String(_e),!0),d(re,!1),d(ee,null),d(ot,null),qt()}finally{_t=null}}'
    )

    new_bt = (
        f'{MARKER}'
        'async function __selenWaitBackoff(ms,sig){'
        'return new Promise(res=>{'
        'let done=!1;const fin=()=>{if(!done){done=!0;clearTimeout(tm);window.removeEventListener("online",onOn);sig&&sig.removeEventListener("abort",onAb);res()}};'
        'const onOn=()=>fin(),onAb=()=>fin();'
        'const tm=setTimeout(fin,ms);'
        'window.addEventListener("online",onOn,{once:!0});'
        'sig&&sig.addEventListener("abort",onAb,{once:!0});'
        '})}'
        'async function __selenHydrateSession(sid){'
        'if(!sid||sid.startsWith("draft-"))return !1;'
        'try{const r=await fetch(`/api/sessions/${encodeURIComponent(sid)}`,{credentials:"include",cache:"no-store"});'
        'if(!r.ok)return !1;const data=await r.json().catch(()=>null);'
        'if(data&&data.session&&Array.isArray(data.session.messages)){'
        'const srvMsgs=data.session.messages,curMsgs=a(S).messages||[];'
        'const lastSrv=srvMsgs[srvMsgs.length-1];'
        'if(lastSrv&&lastSrv.role==="assistant"&&(srvMsgs.length>=curMsgs.length||data.session.updatedAt!==a(S).updatedAt)){'
        'd(S,data.session,!0);'
        '(()=>{const __d={type:"session",runs:Array.isArray(data.session?.runChanges)?data.session.runChanges:[]};'
        'window.__selenLastRunChangesEvent=__d;window.dispatchEvent(new CustomEvent("selen:run-changes",{detail:__d}))})();'
        'd(j,null),d(ie,""),d(he,""),d(Ee,!0),d(ae,[],!0),d(fe,[],!0),d(Pe,!1),d(ot,null),d(re,!1),d(ee,null),qt();'
        'await Lt();zt();return !0}}}catch{}return !1}'
        'async function __selenRecoverStream(runIdHint,sidHint,cwdHint,startedAtMs,origErr){'
        'const __fo={credentials:"include",cache:"no-store"};'
        'const __delays=[600,1000,1500,2000,3000,4000,5000,6000];'
        'let __rid=runIdHint||a(ee)||null;'
        'let __sid=sidHint||(!a(S).id.startsWith("draft-")?a(S).id:null);'
        'd(ce,[...a(ce).slice(-300),`[reconnect] Koneksi stream terputus (${origErr instanceof Error?origErr.message:String(origErr||"EOF")}) — menyambung ulang…`],!0);'
        'd(j,"Koneksi terputus sementara — menyambung ulang ke proses berjalan…",!0);'
        'for(let __k=0;__k<__delays.length;__k++){'
        'if(!a(re))return !0;'
        'if(__k>0){const __wsig=new AbortController;_t=__wsig;await __selenWaitBackoff(__delays[__k-1],__wsig.signal);if(__wsig.signal.aborted||!a(re))return !0}'
        'try{'
        'if(!__rid){'
        'let __ar=await fetch(`/api/runs/active?cwd=${encodeURIComponent(cwdHint||a(h)||a(i).sandboxDir)}`,__fo).catch(()=>null);'
        'let __aj=__ar&&__ar.ok?await __ar.json().catch(()=>({runs:[]})):{runs:[]};'
        'let __list=Array.isArray(__aj.runs)?__aj.runs:[];'
        'if(__list.length===0){__ar=await fetch("/api/runs/active",__fo).catch(()=>null);__aj=__ar&&__ar.ok?await __ar.json().catch(()=>({runs:[]})):{runs:[]};__list=Array.isArray(__aj.runs)?__aj.runs:[]}'
        'const __match=(__sid&&__list.find(x=>(x.dbSessionId||x.sessionId)===__sid))||__list[0];'
        'if(__match){__rid=__match.runId;__sid=__sid||__match.dbSessionId||__match.sessionId||null}'
        '}'
        'if(__rid){'
        'd(ee,__rid,!0);'
        '_t=new AbortController;'
        'const __Y=await fetch(`/api/runs/${encodeURIComponent(__rid)}/stream`,{credentials:"include",cache:"no-store",signal:_t.signal});'
        'if(__Y.ok){'
        'd(j,null);'
        'await ut(__Y,startedAtMs);'
        'if(!a(re))return !0;'
        'continue'
        '}'
        'if(__Y.status===404){__rid=null;if(await __selenHydrateSession(__sid||(!a(S).id.startsWith("draft-")?a(S).id:null)))return !0}'
        '}else if(await __selenHydrateSession(__sid||(!a(S).id.startsWith("draft-")?a(S).id:null))){return !0}'
        '}catch(__re){'
        'if(__re instanceof Error&&__re.name==="AbortError")return !0;'
        'd(ce,[...a(ce).slice(-300),`[reconnect] percobaan ${__k+1} gagal: ${__re instanceof Error?__re.message:String(__re)}`],!0)'
        '}}'
        'if(await __selenHydrateSession(__sid||(!a(S).id.startsWith("draft-")?a(S).id:null)))return !0;'
        'const __partial=a(ie).replace(/\\n*\\u2063\\n*/g,"\\n\\n").trim();'
        'const __closedW=a(W).map(ev=>ev.status==="running"?{...ev,status:"error",summary:ev.summary||"Koneksi terputus"}:ev);'
        'if(__partial||__closedW.length>0){'
        'const __Re=Ot([],a(ae));'
        'const __note="\\n\\n> *[Koneksi terputus sementara — muat ulang halaman untuk melihat hasil akhir di server]*";'
        'd(S,{...a(S),messages:[...a(S).messages,{id:`assistant-partial-${Date.now()}`,role:"assistant",'
        'content:__partial?`${__partial}${__note}`:"> *[Koneksi terputus saat proses berjalan — muat ulang halaman untuk memeriksa hasil di server]*",'
        'timestamp:new Date().toISOString(),model:a(G),durationMs:Date.now()-startedAtMs,'
        'toolEvents:__closedW.length>0?__closedW:void 0,improvements:__Re.length>0?__Re:void 0,files:a(fe).length>0?[...a(fe)]:void 0,'
        'reasoning:a(he).trim()||void 0}],improvements:Ot(a(S).improvements,__Re)},!0)}'
        'd(j,origErr instanceof Error?`${origErr.message} (gagal menyambung ulang — muat ulang halaman bila proses masih berjalan di server)`:'
        '"Koneksi terputus sebelum selesai — muat ulang halaman untuk memeriksa hasil di server.",!0),'
        'd(ie,""),d(he,""),d(Ee,!0),d(ae,[],!0),d(fe,[],!0),d(Pe,!1),d(re,!1),d(ee,null),d(ot,null),qt(),await Lt();return !1}'
        'async function bt(p){var Se;const w=(p??a(xe)).trim(),L=p?[]:[...a(Be)];'
        'if(!w&&L.length===0||a(re)||a(ve))return;'
        'if(!p&&L.length===0&&w.startsWith("/")){await je(w);return}'
        'p||d(Be,[],!0);const O=w;d(j,null),d(ie,""),d(he,""),d(Ee,!0),d(W,[],!0),d(ae,[],!0),d(fe,[],!0),d(Pe,!1),d(ot,null),d(st,null),d(Rt,0),'
        'p||(d(xe,""),await sa(),Nn());'
        'const z=L.length>0?L.map(_e=>`[Lampiran: ${_e.name}]`).join("  "):"",Y=z?O?`${z}\n\n${O}`:z:O,'
        'K={id:`user-${Date.now()}`,role:"user",content:Y,timestamp:new Date().toISOString()},'
        'Z=a(S).id.startsWith("draft-");'
        'd(S,{...a(S),title:a(S).messages.length===0?(O||((Se=L[0])==null?void 0:Se.name)||"Lampiran").slice(0,56):a(S).title,'
        'updatedAt:new Date().toISOString(),messages:[...a(S).messages,K]},!0),await zt(),d(re,!0);'
        'const te=Date.now();qt(),Tt=setInterval(()=>{d(Rt,Date.now()-te)},120),_t=new AbortController;'
        'const _e=Z?a(h)||a(i).sandboxDir:a(S).cwd||a(h)||a(i).sandboxDir;'
        'try{const Ge=await fetch("/api/chat/stream",{method:"POST",headers:{"Content-Type":"application/json"},signal:_t.signal,'
        'body:JSON.stringify({message:O,sessionId:Z?void 0:a(S).id,provider:a(Q)||a(i).activeProvider,model:a(G),cwd:_e,approvalMode:a(U),planMode:a(de),reasoningEffort:a(be)==="auto"?void 0:a(be),attachments:L.length>0?L:void 0})});'
        'if(!Ge.ok){const Re=await Ge.json().catch(()=>({}));const __he=new Error(Re.error||`Request failed (${Ge.status})`);__he.__httpStatus=Ge.status;throw __he}'
        'await ut(Ge,te);'
        'if(a(re)){await __selenRecoverStream(a(ee),a(S).id.startsWith("draft-")?null:a(S).id,_e,te,null)}}'
        'catch(_eErr){'
        'if(_eErr instanceof Error&&_eErr.name==="AbortError"){'
        'd(ce,[...a(ce).slice(-300),"[run] cancelled by user"],!0),d(re,!1),d(ee,null),d(ot,null),qt()'
        '}else if(_eErr&&typeof _eErr==="object"&&"__httpStatus" in _eErr){'
        'd(j,_eErr instanceof Error?_eErr.message:String(_eErr),!0),d(re,!1),d(ee,null),d(ot,null),qt()'
        '}else{'
        'await __selenRecoverStream(a(ee),a(S).id.startsWith("draft-")?null:a(S).id,_e,te,_eErr)'
        '}}finally{_t=null}}'
    )
    js = replace_exact(js, old_bt, new_bt, "bt() resilient SSE auto-reattach")

    # 3. Also harden Qr() so reattach doesn't wipe visible state before fetch succeeds,
    #    and reloads session from SQLite if all retries fail.
    old_qr_tail = (
        'catch(p){const __ab=p instanceof Error&&p.name==="AbortError";'
        '__ab||d(ce,[...a(ce).slice(-300),`[reattach] ${String(p)}`],!0);'
        'd(re,!1),d(Pe,!1),d(ee,null),qt();'
        'if(!__ab&&retryN<6){_t=null;await new Promise(r=>setTimeout(r,800));return Qr(retryN+1)}}'
    )
    new_qr_tail = (
        'catch(p){const __ab=p instanceof Error&&p.name==="AbortError";'
        '__ab||d(ce,[...a(ce).slice(-300),`[reattach] ${String(p)}`],!0);'
        'if(!__ab&&retryN<6){_t=null;d(re,!1);await new Promise(r=>setTimeout(r,Math.min(4000,800*(retryN+1))));return Qr(retryN+1)}'
        'if(!__ab&&!a(S).id.startsWith("draft-")){await __selenHydrateSession(a(S).id)}'
        'd(re,!1),d(Pe,!1),d(ee,null),qt()}'
    )
    js = replace_exact(js, old_qr_tail, new_qr_tail, "Qr() resilient catch")

    # 4. Syntax-check the entire patched ESM chunk with `node --check` BEFORE packing!
    with tempfile.NamedTemporaryFile("w", suffix=".mjs", encoding="utf-8", delete=False) as tf:
        tf.write(js)
        tmp_path = pathlib.Path(tf.name)
    try:
        chk = subprocess.run(["node", "--check", str(tmp_path)], capture_output=True, text=True)
        if chk.returncode != 0:
            print("NODE SYNTAX CHECK FAILED:\n", chk.stderr, file=sys.stderr)
            return 1
    finally:
        tmp_path.unlink(missing_ok=True)

    files[NODE_KEY] = js.encode("utf-8")
    BIN_PATH.write_bytes(pack_spa(files))
    print(f"OK: Patched {NODE_KEY} (node --check passed) and repacked {BIN_PATH} ({BIN_PATH.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
