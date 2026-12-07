# Laporan Rilis SelenCode v0.5.79 — Perbaikan Process Tree `bg_stop` & Klasifikasi Windows `exit code 9009`

- **Versi target:** `v0.5.79`
- **Jumlah butir:** 2
- **Commit CI hijau:** `601eddf` (GitHub Actions CI `#47865073300`: Linux & Windows x64 2/2 lulus)

## Ringkasan Vonis

- Butir 1 — LULUS: `BgManager::stop`, `BgManager::stop_all`, dan `Drop` di `src/tools/bg.rs` kini menghentikan seluruh process tree anak (Windows `taskkill /F /T /PID` dengan `CREATE_NO_WINDOW` sebelum `child.kill()`, Unix `process_group(0)` + `kill -TERM/-KILL -<pid>`) dan diverifikasi lulus oleh `bg_manager_stop_kills_child_process_tree_without_orphans` di CI Linux & Windows x64.
- Butir 2 — LULUS: `classify_verify_failure` di `src/agent/corrector.rs` kini mengenali `exit_code == 9009` Windows, stub Microsoft Store Python (`"python was not found; run without arguments to install"`), serta galat sintaks `cmd.exe` sebagai `LaunchOrShellError` (`gagal-jalan-di-shell`) sambil mempertahankan kegagalan runtime nyata sebagai `ExecutionFailure`, lulus penuh di `v0570_verify_cap_failure_classes_and_aspect_aggregation`.

## Detail Perubahan

### 1. Perbaikan 1 — Hentikan Process Tree Anak pada `bg_stop` / `stop_all` / `Drop` (`src/tools/bg.rs`)
- Menambahkan `terminate_process_tree(pid)` lintas platform (`taskkill /F /T /PID <pid>` dengan `CREATE_NO_WINDOW` di Windows; `process_group(0)` saat spawn + sinyal ke `-<pid>` di Unix).
- Menjalankan `terminate_process_tree(pid)` sebelum `stop_tx` / `child.kill()` saat job masih berstatus `Running`, sehingga proses anak seperti `python -m http.server` di bawah `cmd.exe` tidak lagi tertinggal sebagai orphan atau menahan handle pipe stdout/stderr tetap terbuka.
- Menambahkan uji regresi `bg_manager_stop_kills_child_process_tree_without_orphans` di `tests/stage3_exec_model.rs` (memakai skrip `child.cmd` + `ping` di Windows dan subshell `sleep` di Unix).

### 2. Perbaikan 2 — Klasifikasi Windows `exit code 9009` & App Execution Alias (`src/agent/corrector.rs`)
- Memperluas `classify_verify_failure` agar `exit_code == 9009`, pesan stub Microsoft Store Python, dan galat sintaks `cmd.exe` (`was unexpected at this time.`, `the syntax of the command is incorrect.`) diklasifikasikan sebagai `VerifyFailureClass::LaunchOrShellError` (`gagal-jalan-di-shell`).
- Menambahkan 5 asersi kasus Windows + kontrol `ZeroDivisionError` di `tests/v0570_verify_cap_failure_classes_and_aspect_aggregation.rs`.

## Tabel Regresi

| Metrik / Pemeriksaan | Sebelum (v0.5.78) | Sesudah (v0.5.79) | Status |
|---|---|---|---|
| CI Linux (`Cargo Test & Visual Render`) | 100% lulus | 100% lulus (`#47865073300`) | LULUS |
| CI Windows x64 (`Cargo Test & Check`) | 100% lulus | 100% lulus (`#47865073300`) | LULUS |
| `stage3_exec_model` (jumlah tes lulus) | 7 lulus | 8 lulus (termasuk tes orphan process tree) | LULUS |
| `v0570_verify_cap_failure_classes` (kasus Windows 9009) | 0 kasus | 5 asersi baru lulus | LULUS |

## Tidak Diubah

- Seluruh fitur `v0.5.78` (`CLI /undo` lewat `run_changes`, auto-resume `selen run`, unified context window, `frontend-design` gate, `browser_exec` `check_reachability`/`tap`/`verify_flow`, per-run approval classes, dan bounded 2-shot visual review) tidak diubah.
- Kebijakan keamanan sandbox, larangan perintah destruktif `is_forbidden_command`, dan gerbang verifikasi kegagalan runtime (`ExecutionFailure`) tetap utuh.
