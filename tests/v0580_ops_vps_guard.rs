//! Uji otomatis SelenCode v0.5.80 — Guard Ops Web/VPS ala Hermes (`is_ops_vps_mutating_command`):
//! 1. Perintah mutasi/destruktif Ops Web & VPS (systemd, pm2, docker/compose, nginx/caddy/certbot,
//!    firewall ufw/iptables/nft, cron, disk/power, SQL destruktif & migrasi DB, redis flush, ssh/scp/rsync remote)
//!    selalu terklasifikasi `ApprovalClass::DestructiveOrExternal` dan TIDAK PERNAH auto-approved oleh
//!    `grant_all_safe_for_run()` maupun `grant_class(WorkspaceShell)`.
//! 2. Perintah inspeksi baca-saja (`systemctl status`, `pm2 list/logs`, `docker ps/logs`, `nginx -t`,
//!    `ufw status`, `iptables -L`, `crontab -l`, `kill -0`, `SELECT`, `redis-cli ping`) tidak salah dicap merah.
//! 3. Pengeditan kode/skrip/migrasi di dalam workspace (`write_file`/`edit_file`) tidak salah blokir oleh isi diff,
//!    sedangkan path sensitif/luar workspace (`.env`, `/etc/...`, `../...`, `.ssh/...`) tetap merah.

use selencode::security::{
    classify_approval, is_ops_vps_mutating_command, ApprovalClass, ApprovalMode, ApprovalPolicy,
};

#[test]
fn v0580_ops_vps_mutating_commands_always_require_destructive_approval() {
    let mutating_cmds = [
        // Systemd & SysV
        "systemctl restart nginx",
        "systemctl stop myapp.service",
        "systemctl disable myapp",
        "systemctl daemon-reload",
        "sudo systemctl reload caddy",
        "/usr/bin/systemctl restart web",
        "service nginx restart",
        // PM2, Supervisor, Kill
        "pm2 restart web",
        "pm2 delete all",
        "pm2 stop 0",
        "echo build_ok && NODE_ENV=production pm2 reload api",
        "supervisorctl restart worker",
        "kill -9 12345",
        "pkill -f node",
        // Docker & Compose
        "docker rm -f web",
        "docker stop web",
        "docker system prune -af",
        "docker volume prune -f",
        "docker compose down -v",
        "docker compose -f docker-compose.prod.yml down",
        "docker compose -f prod.yml up -d --build",
        "docker-compose -f prod.yml restart api",
        // Reverse proxy & SSL
        "nginx -s reload",
        "nginx -c /etc/nginx/nginx.conf -s stop",
        "caddy reload --config Caddyfile",
        "apache2ctl graceful",
        "certbot renew --force-renewal",
        // Firewall, Cron, Disk, Power, Admin
        "ufw allow 8080/tcp",
        "ufw disable",
        "iptables -A INPUT -p tcp --dport 22 -j DROP",
        "iptables -F",
        "nft flush ruleset",
        "crontab -r",
        "reboot",
        "shutdown -h now",
        "mkfs.ext4 /dev/sdb1",
        "dd if=/dev/zero of=disk.img bs=1M count=10",
        "userdel olduser",
        // Database destructive & migrations
        r#"psql -d prod -c "DROP TABLE users;""#,
        r#"mysql app -e "TRUNCATE TABLE sessions;""#,
        r#"sqlite3 app.db "DELETE FROM orders;""#,
        r#"psql -d prod -c "ALTER TABLE users DROP COLUMN phone;""#,
        "npx prisma migrate deploy",
        "npx prisma db push",
        "alembic upgrade head",
        "python manage.py migrate",
        "redis-cli FLUSHALL",
        "redis-cli config set requirepass secret",
        // Remote SSH/SCP/Rsync
        "ssh ubuntu@10.0.0.5 'uptime'",
        "scp dist.tar.gz ubuntu@10.0.0.5:/var/www/",
        "rsync -avz ./dist/ deploy@prod:/var/www/app/",
    ];

    let mut pol = ApprovalPolicy::new(ApprovalMode::Ask);
    pol.grant_all_safe_for_run();
    pol.grant_class(ApprovalClass::WorkspaceShell);

    for cmd in mutating_cmds {
        assert!(
            is_ops_vps_mutating_command(cmd),
            "perintah Ops VPS mutatif harus terdeteksi: {cmd}"
        );
        let title = format!("run_shell: {cmd}");
        assert_eq!(
            classify_approval(&title, ""),
            ApprovalClass::DestructiveOrExternal,
            "classify_approval harus DestructiveOrExternal untuk: {cmd}"
        );
        assert!(
            !pol.is_auto_allowed_for(&title, ""),
            "perintah Ops VPS TIDAK BOLEH auto-approved oleh grant_all_safe_for_run: {cmd}"
        );
    }
}

#[test]
fn v0580_read_only_ops_inspection_commands_do_not_false_positive() {
    let readonly_cmds = [
        "systemctl status nginx --no-pager",
        "systemctl is-active myapp",
        "journalctl -u myapp -n 50 --no-pager",
        "service nginx status",
        "pm2 list",
        "pm2 status",
        "pm2 logs web --lines 50 --nostream",
        "pm2 describe web",
        "supervisorctl status",
        "kill -0 1234",
        "docker ps -a",
        "docker logs --tail 100 web",
        "docker images",
        "docker inspect web",
        "docker compose -f docker-compose.prod.yml ps",
        "docker compose -f docker-compose.prod.yml logs --tail 50",
        "nginx -t",
        "caddy validate --config Caddyfile",
        "apache2ctl configtest",
        "certbot certificates",
        "ufw status verbose",
        "iptables -L -n",
        "nft list ruleset",
        "crontab -l",
        r#"psql -d prod -c "SELECT count(*) FROM users;""#,
        r#"mysql app -e "SHOW TABLES;""#,
        "npx prisma migrate status",
        "alembic current",
        "redis-cli ping",
        "redis-cli info memory",
        "redis-cli config get maxmemory",
        "rsync -av ./dist/ ./backup/",
    ];

    for cmd in readonly_cmds {
        assert!(
            !is_ops_vps_mutating_command(cmd),
            "perintah inspeksi baca-saja TIDAK boleh kena false positive: {cmd}"
        );
        let title = format!("run_shell: {cmd}");
        assert_ne!(
            classify_approval(&title, ""),
            ApprovalClass::DestructiveOrExternal,
            "perintah inspeksi baca-saja tidak boleh masuk DestructiveOrExternal: {cmd}"
        );
    }
}

#[test]
fn v0580_file_edits_with_ops_diff_content_stay_workspace_write_but_sensitive_paths_stay_red() {
    // Mengedit skrip deploy atau migrasi SQL di dalam workspace tetap kelas WorkspaceWrite
    assert_eq!(
        classify_approval(
            "write_file scripts/deploy.sh",
            "diff scripts/deploy.sh\n+pm2 restart web\n+systemctl reload nginx\n"
        ),
        ApprovalClass::WorkspaceWrite
    );
    assert_eq!(
        classify_approval(
            "edit_file migrations/002_cleanup.sql",
            "diff migrations/002_cleanup.sql\n+DROP TABLE IF EXISTS tmp_cache;\n"
        ),
        ApprovalClass::WorkspaceWrite
    );

    // Path sensitif atau di luar workspace tetap DestructiveOrExternal
    for bad_title in [
        "write_file .env",
        "edit_file .env.production",
        "write_file ../outside.sh",
        "edit_file /etc/nginx/sites-available/app",
        "write_file .ssh/authorized_keys",
    ] {
        assert_eq!(
            classify_approval(bad_title, "diff"),
            ApprovalClass::DestructiveOrExternal,
            "path sensitif wajib tetap DestructiveOrExternal: {bad_title}"
        );
    }
}
