/* SelenCode v0.5.77 — Panel Perubahan Berkas (Moonlit sheet/drawer + in-sheet diff + pulihkan run) */
(() => {
  if (window.__selenChangesPanelMounted) return;
  window.__selenChangesPanelMounted = true;

  const state = {
    runs: [], // array of RunChangeSummary (oldest -> newest)
    selectedRunId: null,
    open: false,
    view: "list", // "list" | "diff"
    activeFile: null, // relPath
    diffCache: new Map(), // `${runId}::${relPath}` -> RunFileDiff
    diffLoading: false,
    diffError: null,
    confirmRestore: false,
    restoring: false,
    restoreError: null,
  };

  let barSlot = null;
  let rootEl = null;

  function esc(str) {
    return String(str ?? "")
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function fmtBytes(n) {
    const num = Number(n || 0);
    if (num < 1024) return `${num} B`;
    if (num < 1024 * 1024) return `${(num / 1024).toFixed(1)} KB`;
    return `${(num / (1024 * 1024)).toFixed(1)} MB`;
  }

  function splitPath(rel) {
    const clean = String(rel || "").replace(/\\/g, "/");
    const idx = clean.lastIndexOf("/");
    if (idx < 0) return { name: clean, dir: "" };
    return { name: clean.slice(idx + 1), dir: clean.slice(0, idx) };
  }

  function statusMeta(st) {
    if (st === "added") return { sym: "+", cls: "is-added", label: "baru" };
    if (st === "deleted") return { sym: "−", cls: "is-deleted", label: "dihapus" };
    return { sym: "~", cls: "is-modified", label: "diubah" };
  }

  function currentRun() {
    if (!state.runs.length) return null;
    if (state.selectedRunId) {
      const found = state.runs.find((r) => r.runId === state.selectedRunId);
      if (found) return found;
    }
    return state.runs[state.runs.length - 1];
  }

  function upsertRun(summary) {
    if (!summary || !summary.runId || !Number(summary.fileCount)) return;
    const idx = state.runs.findIndex((r) => r.runId === summary.runId);
    if (idx >= 0) {
      state.runs[idx] = summary;
    } else {
      state.runs.push(summary);
    }
    state.selectedRunId = summary.runId;
  }

  function ensureBarSlot() {
    if (barSlot && barSlot.isConnected) return barSlot;
    const composerWrap = document.querySelector(".composer-wrap");
    if (!composerWrap) return null;
    const region = composerWrap.querySelector('[role="region"][aria-label="Composer"]');
    const el = document.createElement("div");
    el.className = "selen-changes-bar-slot";
    el.setAttribute("data-selen-changes-bar", "1");
    if (region && region.parentNode === composerWrap) {
      composerWrap.insertBefore(el, region);
    } else {
      composerWrap.prepend(el);
    }
    barSlot = el;
    return barSlot;
  }

  function ensureSheetRoot() {
    if (rootEl && rootEl.isConnected) return rootEl;
    const el = document.createElement("div");
    el.className = "selen-changes-root";
    el.setAttribute("data-selen-changes-sheet-root", "1");
    document.body.appendChild(el);
    rootEl = el;
    return rootEl;
  }

  function openSheet() {
    if (!currentRun()) return;
    state.open = true;
    state.view = "list";
    state.activeFile = null;
    state.confirmRestore = false;
    state.restoreError = null;
    render();
  }

  function closeSheet() {
    state.open = false;
    state.confirmRestore = false;
    state.restoreError = null;
    render();
  }

  async function openFileDiff(relPath) {
    const run = currentRun();
    if (!run) return;
    state.view = "diff";
    state.activeFile = relPath;
    state.diffError = null;
    const key = `${run.runId}::${relPath}`;
    if (state.diffCache.has(key)) {
      state.diffLoading = false;
      render();
      return;
    }
    state.diffLoading = true;
    render();
    try {
      const resp = await fetch(
        `/api/runs/${encodeURIComponent(run.runId)}/diff?path=${encodeURIComponent(relPath)}`,
        { credentials: "include", cache: "no-store" }
      );
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok || !data.diff) {
        state.diffError = data.error || "Gagal memuat diff berkas.";
      } else {
        state.diffCache.set(key, data.diff);
      }
    } catch {
      state.diffError = "Koneksi terputus saat memuat diff.";
    } finally {
      state.diffLoading = false;
      render();
    }
  }

  async function executeRestore() {
    const run = currentRun();
    if (!run || state.restoring) return;
    state.restoring = true;
    state.restoreError = null;
    render();
    try {
      const resp = await fetch(`/api/runs/${encodeURIComponent(run.runId)}/restore`, {
        method: "POST",
        credentials: "include",
        headers: { "Content-Type": "application/json" },
      });
      const data = await resp.json().catch(() => ({}));
      if (!resp.ok) {
        state.restoreError = data.error || "Gagal memulihkan run.";
      } else {
        if (data.changes) {
          upsertRun(data.changes);
        } else {
          run.restoredAt = new Date().toISOString();
        }
        state.confirmRestore = false;
      }
    } catch {
      state.restoreError = "Koneksi gagal saat memulihkan run.";
    } finally {
      state.restoring = false;
      render();
    }
  }

  function renderDiffHtml(diffObj) {
    if (!diffObj) return `<div class="selen-diff-empty">Diff tidak tersedia.</div>`;
    if (diffObj.isBinary) {
      const szText =
        diffObj.status === "deleted"
          ? `sebelum ${fmtBytes(diffObj.beforeSize)}`
          : diffObj.status === "added"
            ? `${fmtBytes(diffObj.afterSize)}`
            : `${fmtBytes(diffObj.beforeSize)} → ${fmtBytes(diffObj.afterSize)}`;
      return `<div class="selen-diff-empty">Berkas biner (${esc(szText)}) — tidak ada diff teks.</div>`;
    }
    const raw = String(diffObj.diff || "");
    if (!raw.trim()) {
      return `<div class="selen-diff-empty">Tidak ada perbedaan teks.</div>`;
    }
    const lines = raw.split(/\r?\n/);
    const rendered = lines
      .map((line) => {
        let cls = "is-ctx";
        if (line.startsWith("+++") || line.startsWith("---")) cls = "is-meta";
        else if (line.startsWith("@@")) cls = "is-hunk";
        else if (line.startsWith("+")) cls = "is-add";
        else if (line.startsWith("-")) cls = "is-del";
        return `<span class="selen-diff-line ${cls}">${esc(line || " ")}</span>`;
      })
      .join("");
    return `<div class="selen-diff-wrap" role="region" aria-label="Diff berkas">${rendered}</div>`;
  }

  function renderBar() {
    const slot = ensureBarSlot();
    if (!slot) return;
    const run = currentRun();
    if (!run || !run.fileCount) {
      slot.innerHTML = "";
      slot.style.display = "none";
      return;
    }
    slot.style.display = "";
    const restored = Boolean(run.restoredAt);
    const labelText = restored
      ? `${run.fileCount} berkas · Dipulihkan`
      : `${run.fileCount} berkas berubah`;
    const iconSvg = restored
      ? `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M20 6 9 17l-5-5"/></svg>`
      : `<svg width="14" height="14" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" aria-hidden="true"><path d="M14.5 2H6a2 2 0 0 0-2 2v16a2 2 0 0 0 2 2h12a2 2 0 0 0 2-2V7.5L14.5 2z"/><polyline points="14 2 14 8 20 8"/><path d="M9 15h6"/><path d="M12 12v6"/></svg>`;
    slot.innerHTML = `
      <button type="button" class="selen-changes-bar ${restored ? "is-restored" : ""}" aria-expanded="${state.open ? "true" : "false"}" aria-label="Buka panel perubahan berkas">
        <span class="selen-changes-bar-left">
          <span class="selen-changes-bar-icon">${iconSvg}</span>
          <span class="selen-changes-bar-label">${esc(labelText)}</span>
          <span class="selen-changes-bar-sep" aria-hidden="true">·</span>
          <span class="selen-changes-stats">
            <span class="selen-stat-add">+${Number(run.addedLines || 0)}</span>
            <span class="selen-stat-rem">−${Number(run.removedLines || 0)}</span>
          </span>
        </span>
        <span class="selen-changes-bar-right">
          ${restored ? `<span class="selen-changes-restored-pill">Dipulihkan</span>` : `<span>Lihat</span>`}
          <span aria-hidden="true">▸</span>
        </span>
      </button>
    `;
    const btn = slot.querySelector(".selen-changes-bar");
    if (btn) btn.addEventListener("click", openSheet);
  }

  function renderSheet() {
    const root = ensureSheetRoot();
    const run = currentRun();
    if (!state.open || !run) {
      root.classList.remove("is-open");
      root.innerHTML = "";
      return;
    }

    const restored = Boolean(run.restoredAt);
    const inDiff = state.view === "diff" && state.activeFile;
    const activeFileObj = inDiff
      ? (run.files || []).find((f) => f.relPath === state.activeFile) || null
      : null;

    let headerHtml = "";
    let bodyHtml = "";
    let footerHtml = "";

    if (inDiff) {
      const sp = splitPath(state.activeFile);
      const sm = statusMeta(activeFileObj?.status);
      headerHtml = `
        <div class="selen-changes-header">
          <div class="selen-changes-header-main">
            <button type="button" class="selen-changes-icon-btn" data-action="back" aria-label="Kembali ke daftar berkas">
              <span aria-hidden="true">←</span>
              <span>Daftar</span>
            </button>
            <div class="selen-changes-title-col">
              <h3 class="selen-changes-title" title="${esc(state.activeFile)}">${esc(sp.name)}</h3>
              <span class="selen-changes-subtitle">
                <span class="selen-status-badge ${sm.cls}">${sm.sym}</span>
                <span>${esc(sp.dir || sm.label)}</span>
                ${
                  activeFileObj && !activeFileObj.isBinary
                    ? `<span class="selen-changes-stats"><span class="selen-stat-add">+${activeFileObj.addedLines}</span><span class="selen-stat-rem">−${activeFileObj.removedLines}</span></span>`
                    : ""
                }
              </span>
            </div>
          </div>
          <button type="button" class="selen-changes-icon-btn" data-action="close" aria-label="Tutup panel perubahan">✕</button>
        </div>
      `;
      if (state.diffLoading) {
        bodyHtml = `<div class="selen-diff-empty">Memuat diff berkas…</div>`;
      } else if (state.diffError) {
        bodyHtml = `<div class="selen-diff-empty">${esc(state.diffError)}</div>`;
      } else {
        const diffObj = state.diffCache.get(`${run.runId}::${state.activeFile}`);
        bodyHtml = renderDiffHtml(diffObj);
      }
      footerHtml = `
        <div class="selen-changes-footer">
          <span class="selen-changes-footer-note" title="${esc(state.activeFile)}">${esc(state.activeFile)}</span>
          <div class="selen-changes-footer-actions">
            <button type="button" class="selen-btn" data-action="back">← Kembali</button>
          </div>
        </div>
      `;
    } else {
      const runSelector =
        state.runs.length > 1
          ? `<select class="selen-changes-run-select" data-action="select-run" aria-label="Pilih run">${state.runs
              .map((r, i) => {
                const label = `Run #${i + 1} (${r.fileCount} berkas)`;
                return `<option value="${esc(r.runId)}" ${r.runId === run.runId ? "selected" : ""}>${esc(label)}</option>`;
              })
              .join("")}</select>`
          : "";
      headerHtml = `
        <div class="selen-changes-header">
          <div class="selen-changes-header-main">
            <div class="selen-changes-title-col">
              <h3 class="selen-changes-title">Perubahan Berkas</h3>
              <span class="selen-changes-subtitle">
                <span>${run.fileCount} berkas</span>
                <span aria-hidden="true">·</span>
                <span class="selen-changes-stats">
                  <span class="selen-stat-add">+${Number(run.addedLines || 0)}</span>
                  <span class="selen-stat-rem">−${Number(run.removedLines || 0)}</span>
                </span>
                ${runSelector}
              </span>
            </div>
          </div>
          <button type="button" class="selen-changes-icon-btn" data-action="close" aria-label="Tutup panel perubahan">✕</button>
        </div>
      `;

      const rowsHtml = (run.files || [])
        .map((f) => {
          const sp = splitPath(f.relPath);
          const sm = statusMeta(f.status);
          const right = f.isBinary
            ? `<span class="selen-file-binary-chip">biner · ${esc(fmtBytes(f.status === "deleted" ? f.beforeSize : f.afterSize))}</span>`
            : `<span class="selen-changes-stats"><span class="selen-stat-add">+${Number(f.addedLines || 0)}</span><span class="selen-stat-rem">−${Number(f.removedLines || 0)}</span></span>`;
          return `
            <li>
              <button type="button" class="selen-changes-row" data-file="${esc(f.relPath)}" title="${esc(f.relPath)} (${sm.label})">
                <span class="selen-changes-row-left">
                  <span class="selen-status-badge ${sm.cls}" aria-label="${sm.label}">${sm.sym}</span>
                  <span class="selen-file-path-wrap">
                    <span class="selen-file-name">${esc(sp.name)}</span>
                    ${sp.dir ? `<span class="selen-file-dir">${esc(sp.dir)}</span>` : ""}
                  </span>
                </span>
                ${right}
              </button>
            </li>
          `;
        })
        .join("");

      bodyHtml = `<ul class="selen-changes-list">${rowsHtml}</ul>`;

      if (restored) {
        footerHtml = `
          <div class="selen-changes-footer">
            <span class="selen-changes-restored-pill">✓ Run ini sudah dipulihkan</span>
            <div class="selen-changes-footer-actions">
              <button type="button" class="selen-btn" data-action="close">Tutup</button>
            </div>
          </div>
        `;
      } else if (state.confirmRestore) {
        footerHtml = `
          <div class="selen-changes-footer">
            <span class="selen-changes-footer-note">${
              state.restoreError
                ? esc(state.restoreError)
                : `Pulihkan ${run.fileCount} berkas ke sebelum run?`
            }</span>
            <div class="selen-changes-footer-actions">
              <button type="button" class="selen-btn" data-action="cancel-restore" ${state.restoring ? "disabled" : ""}>Batal</button>
              <button type="button" class="selen-btn selen-btn-danger-solid" data-action="confirm-restore" ${state.restoring ? "disabled" : ""}>${state.restoring ? "Memulihkan…" : "Ya, Pulihkan"}</button>
            </div>
          </div>
        `;
      } else {
        footerHtml = `
          <div class="selen-changes-footer">
            <span class="selen-changes-footer-note">${
              state.restoreError
                ? esc(state.restoreError)
                : "Ketuk berkas untuk melihat diff"
            }</span>
            <div class="selen-changes-footer-actions">
              <button type="button" class="selen-btn selen-btn-danger-outline" data-action="ask-restore">Pulihkan run ini</button>
            </div>
          </div>
        `;
      }
    }

    root.innerHTML = `
      <div class="selen-changes-scrim" data-action="close" aria-hidden="true"></div>
      <section class="selen-changes-sheet" role="dialog" aria-modal="true" aria-label="Panel Perubahan Berkas">
        <div class="selen-changes-handle-row"><span class="selen-changes-handle"></span></div>
        ${headerHtml}
        <div class="selen-changes-body">${bodyHtml}</div>
        ${footerHtml}
      </section>
    `;
    requestAnimationFrame(() => root.classList.add("is-open"));

    root.querySelectorAll('[data-action="close"]').forEach((el) =>
      el.addEventListener("click", closeSheet)
    );
    root.querySelectorAll('[data-action="back"]').forEach((el) =>
      el.addEventListener("click", () => {
        state.view = "list";
        state.activeFile = null;
        render();
      })
    );
    root.querySelectorAll(".selen-changes-row[data-file]").forEach((el) =>
      el.addEventListener("click", () => openFileDiff(el.getAttribute("data-file")))
    );
    const sel = root.querySelector('[data-action="select-run"]');
    if (sel) {
      sel.addEventListener("change", () => {
        state.selectedRunId = sel.value;
        state.confirmRestore = false;
        state.restoreError = null;
        render();
      });
    }
    const askBtn = root.querySelector('[data-action="ask-restore"]');
    if (askBtn) {
      askBtn.addEventListener("click", () => {
        state.confirmRestore = true;
        state.restoreError = null;
        render();
      });
    }
    const cancelBtn = root.querySelector('[data-action="cancel-restore"]');
    if (cancelBtn) {
      cancelBtn.addEventListener("click", () => {
        state.confirmRestore = false;
        state.restoreError = null;
        render();
      });
    }
    const confirmBtn = root.querySelector('[data-action="confirm-restore"]');
    if (confirmBtn) {
      confirmBtn.addEventListener("click", executeRestore);
    }
  }

  function render() {
    renderBar();
    renderSheet();
  }

  function handleEventDetail(detail) {
    if (!detail || typeof detail !== "object") return;
    if (detail.type === "clear") {
      state.runs = [];
      state.selectedRunId = null;
      state.open = false;
      state.view = "list";
      state.activeFile = null;
      state.confirmRestore = false;
      state.restoreError = null;
      render();
      return;
    }
    if (detail.type === "session") {
      const list = Array.isArray(detail.runs) ? detail.runs.filter((r) => r && r.fileCount > 0) : [];
      state.runs = list;
      state.selectedRunId = list.length ? list[list.length - 1].runId : null;
      state.open = false;
      state.view = "list";
      state.activeFile = null;
      state.confirmRestore = false;
      state.restoreError = null;
      render();
      return;
    }
    if (detail.type === "done") {
      if (detail.runChanges && detail.runChanges.fileCount > 0) {
        upsertRun(detail.runChanges);
        // Tetap TERTUTUP secara bawaan (Butir 3): hanya tampilkan 1 baris ringkasan!
        state.open = false;
        render();
      }
    }
  }

  window.addEventListener("selen:run-changes", (ev) => {
    handleEventDetail(ev.detail);
  });

  window.addEventListener("keydown", (ev) => {
    if (ev.key === "Escape" && state.open) {
      if (state.view === "diff") {
        state.view = "list";
        state.activeFile = null;
        render();
      } else {
        closeSheet();
      }
    }
  });

  // Pastikan slot bar tetap terpasang saat Svelte me-render ulang DOM awal.
  const mo = new MutationObserver(() => {
    if (state.runs.length && (!barSlot || !barSlot.isConnected)) {
      renderBar();
    }
  });
  mo.observe(document.documentElement, { childList: true, subtree: true });

  // Replay event awal bila Svelte memuat initialSession sebelum script ini selesai dieksekusi.
  if (window.__selenLastRunChangesEvent) {
    handleEventDetail(window.__selenLastRunChangesEvent);
  }
})();
