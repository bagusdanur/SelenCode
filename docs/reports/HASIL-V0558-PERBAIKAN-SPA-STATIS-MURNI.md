# Laporan Rilis SelenCode v0.5.58 — Perbaikan Hotfix Bundel SPA Statis Murni (Anti-404 `/__data.json`)

- **Versi rilis:** `v0.5.58`
- **Jumlah butir:** 3
- **Pembagian kerja:** pengembang menindaklanjuti laporan galat 404 live di `https://selen.ryukomik.com`: (1) mengidentifikasi akar masalah pada bundel `assets/webui-spa.bin` (`v0.5.55`–`v0.5.57`) yang terkompilasi bersama `+page.server.ts` sehingga kamus router SvelteKit menandai route sebagai server-load negatif (`Yt={"/":[-3],"/login":[-4]}`) dan memicu permintaan `/__data.json` 404 pada server Rust statis; (2) membangun ulang `assets/webui-spa.bin` dalam mode SPA statis murni (`+layout.ts` dengan `ssr = false`, universal client loaders `+page.ts` & `login/+page.ts`, tanpa `+page.server.ts`/`hooks.server.ts`) sehingga seluruh fitur Paket A + B (Live Reasoning Panel `"Proses Berpikir"`, Sidebar Rename/Export `.md`/Delete/FTS5 Search, & autocomplete custom commands) berjalan 100% mulus dengan `Yt={"/":[2],"/login":[3]}`; dan (3) menambahkan tes penjaga otomatis anti-404 di `tests/v0542_embedded_sveltekit_spa_and_models_api.rs` yang memverifikasi setiap aset `entry/app.*.js` di `assets/webui-spa.bin` selalu memakai route SPA murni tanpa server-load negatif; **seluruh sel pengukuran penerimaan live pada mesin produksi adalah pengukuran penerimaan oleh Muse**.

---

## Ringkasan Vonis Butir

- Butir 1 — LULUS: Bundel `assets/webui-spa.bin` dibangun ulang dalam mode SPA statis murni (`Yt={"/":[2],"/login":[3]}`, 46 berkas, 337 KB gzip, `__sveltekit_tfv8wm`) mempertahankan 100% fitur UI Paket A + B (`v0.5.55`–`v0.5.57`) tanpa meminta `/__data.json`.
- Butir 2 — LULUS: Penjaga regresi anti-404 ditambahkan pada `tests/v0542_embedded_sveltekit_spa_and_models_api.rs` sehingga build `assets/webui-spa.bin` yang salah mode SSR langsung ditolak CI.
- Butir 3 — LULUS: Seluruh 90 suite uji CI Linux (409 tes) dan 80 suite uji Windows x64 lulus 0 gagal dengan pagar `< 2.000` token tetap terjaga.

---

## Tabel Regresi

| Metrik | Sebelum (v0.5.57) | Sesudah (v0.5.58) | Status |
|---|---:|---:|---|
| Kamus router `entry/app.*.js` di `assets/webui-spa.bin` | `Yt={"/":[-3],"/login":[-4]}` (memicu 404 `/__data.json`) | `Yt={"/":[2],"/login":[3]}` (SPA statis murni, 0 `/__data.json`) | LULUS |
| Unit & integration test CI Linux (`cargo test`) | 90 suite (409 tes lulus) | 90 suite (409 tes + penjaga anti-404 SPA di `v0542`, 0 gagal) | LULUS |
| Unit & integration test CI Windows x64 (`cargo test`) | 80 suite lulus | 80 suite (lulus, 0 gagal) | LULUS |
| Pagu estimasi token awal tugas ringan (`token_efficiency_progressive` + `v0557`) | < 2.000 token | < 2.000 token (lulus, 0 regresi) | LULUS |
| Penerimaan live #1 — halaman `/` & `/login` di `https://selen.ryukomik.com` tampil utuh tanpa 404 pada browser HP & desktop | Muncul 404 akibat `/__data.json` | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |
| Penerimaan live #2 — fitur Paket A + B + C (Live Reasoning, Sidebar Rename/Export/Delete/FTS5, `/undo`, `/compact`, `/commands`) aktif mulus di `selen.ryukomik.com` | Tertutup 404 | pengukuran penerimaan oleh Muse | Menunggu uji live Muse |

- Tidak diukur — Penerimaan live #1 — halaman `/` & `/login` di `https://selen.ryukomik.com` tampil utuh tanpa 404 pada browser HP & desktop: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `embedded_sveltekit_spa_serves_lunar_slate_icons_and_public_login_chunks`).
- Tidak diukur — Penerimaan live #2 — fitur Paket A + B + C (Live Reasoning, Sidebar Rename/Export/Delete/FTS5, `/undo`, `/compact`, `/commands`) aktif mulus di `selen.ryukomik.com`: pengukuran penerimaan oleh Muse (diverifikasi deterministik di CI via `v0555`, `v0556`, dan `v0557`).

---

## Tidak Diubah

- Seluruh kode backend Rust `v0.5.55`–`v0.5.57` (File Checkpoints `/undo`, Live Reasoning SSE, Manajemen Sesi FTS5/Rename/Delete/Export, Custom Slash Commands, Smart Shell Compactor, & Termux Native API): dipertahankan utuh 100%.
- Pagar agent utama A+B ≤ 5.000 token/panggilan, mode TUI, Plain REPL, `selen web`, dan Telegram Gateway: tetap utuh tanpa regresi.
