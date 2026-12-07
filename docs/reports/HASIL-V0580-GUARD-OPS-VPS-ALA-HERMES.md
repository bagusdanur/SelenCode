# Laporan Rilis SelenCode v0.5.80 — Guard Ops Web/VPS ala Hermes & Fail-Closed Approval Timeout Web

- **Versi target:** `v0.5.80`
- **Jumlah butir:** 2

## Ringkasan Vonis

- Butir 1 — LULUS: Menambahkan `is_ops_vps_mutating_command` di `src/security.rs` untuk mencegat perintah mutasi/destruktif Ops Web & VPS (systemd, PM2, Supervisor, kill, Docker/Compose, Nginx/Caddy/Apache/Certbot, firewall UFW/iptables/nft, cron, disk/power, SQL destruktif & migrasi DB, Redis flush, SSH/SCP/Rsync remote) sebagai `ApprovalClass::DestructiveOrExternal` tanpa false positive pada perintah inspeksi baca-saja maupun diff kode `write_file`/`edit_file`, diverifikasi 3 suite uji di `tests/v0580_ops_vps_guard.rs`.
- Butir 2 — LULUS: Menambahkan fail-closed approval timeout ala Hermes (default 300 detik, dapat dikonfigurasi via `SELEN_APPROVAL_TIMEOUT_SECS`, `0` untuk menonaktifkan) di `src/web/server.rs` sehingga permintaan persetujuan Web yang tidak direspons otomatis ditolak (`timeout_deny`) dan disiarkan sebagai `approval_resolved`.

## Detail Perubahan

### 1. Perbaikan 1 — Guard Ops Web/VPS Deterministik ala Hermes (`src/security.rs`)
- Memperluas `is_destructive_or_external_action` dengan detektor berbasis segmen perintah `is_ops_vps_mutating_command` yang tahan rantai perintah (`&&`, `||`, `;`, `|`), prefix wrapper (`env`, `VAR=VAL`, `nohup`, `timeout`, `sudo`), dan path biner penuh (`/usr/bin/systemctl`).
- Memisahkan evaluasi tool tulis/edit berkas (`write_file`, `edit_file`, `lsp_rename`) agar hanya mengecek bahaya path (`.env`, `/etc/`, `../`, `.ssh/`, `authorized_keys`) dan tidak salah memblokir diff skrip deploy atau file migrasi SQL di dalam workspace.
- Menjaga perintah inspeksi baca-saja (`systemctl status`, `pm2 list/logs`, `docker ps/logs`, `docker compose ps/logs`, `nginx -t`, `caddy validate`, `ufw status`, `iptables -L`, `crontab -l`, `kill -0`, `SELECT`, `redis-cli ping`) tetap aman tanpa false positive.

### 2. Perbaikan 2 — Fail-Closed Web Approval Timeout (`src/web/server.rs`)
- Setiap `PendingApprovalEntry` baru di `selen web` otomatis mendapat watchdog timeout fail-closed (default `300` detik via `SELEN_APPROVAL_TIMEOUT_SECS`). Bila operator tidak merespons hingga batas waktu habis, aksi otomatis ditolak (`false`) dan event `approval_resolved` dengan `decision: "timeout_deny"` disiarkan ke klien Web.

## Tabel Regresi

| Metrik / Pemeriksaan | Sebelum (v0.5.79) | Sesudah (v0.5.80) | Status |
|---|---|---|---|
| Deteksi perintah Ops Web/VPS mutatif (50+ pola) | 6 pola umum | 50+ pola Ops VPS (100% tertangkap di `v0580_ops_vps_guard`) | LULUS |
| False positive perintah Ops baca-saja (32 pola) | 0 | 0 (terverifikasi di `v0580_ops_vps_guard`) | LULUS |
| False positive diff `write_file`/`edit_file` (skrip deploy/SQL) | 0 | 0 (path sensitif tetap merah 5/5) | LULUS |
| Fail-closed approval timeout Web (default detik) | 0 (tanpa timeout) | 300 detik (`timeout_deny`, `SELEN_APPROVAL_TIMEOUT_SECS`) | LULUS |

## Tidak Diubah

- Seluruh fitur `v0.5.78`–`v0.5.79` (`bg_stop` process-tree cleanup, Windows `exit code 9009`, `/undo` via `run_changes`, auto-resume `selen run`, `frontend-design` gate, `browser_exec verify_flow`, dan bounded 2-shot visual polish) tidak diubah.
- `is_forbidden_command` (blokir mutlak perintah fatal seperti fork bomb & wipe disk) dan mode sandbox `bwrap` Linux tetap utuh.
