//! Halaman `/login` tersendiri (mandiri, tanpa memuat bundel aplikasi utama sebelum autentikasi).
//! Desain Moonlit dewasa: permukaan slate desaturasi (#0C0D10 / #13151B), hairline tipis,
//! aksen ungu hemat (#7C6CF6), Plus Jakarta Sans, sempurna di 360–390px mobile maupun desktop.

pub const STANDALONE_LOGIN_HTML: &str = r##"<!doctype html>
<html lang="id" data-theme="moonlit">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1, viewport-fit=cover" />
  <meta name="theme-color" content="#0C0D10" />
  <meta name="robots" content="noindex, nofollow" />
  <title>Masuk · Selen</title>
  <link rel="icon" type="image/svg+xml" href="/favicon.svg" />
  <link rel="manifest" href="/manifest.webmanifest" />
  <link rel="preconnect" href="https://fonts.googleapis.com" />
  <link rel="preconnect" href="https://fonts.gstatic.com" crossorigin />
  <link href="https://fonts.googleapis.com/css2?family=Plus+Jakarta+Sans:wght@400;500;600;700&display=swap" rel="stylesheet" />
  <style>
    :root {
      --bg: #0C0D10;
      --surface: #13151B;
      --surface-2: #181B23;
      --hairline: rgba(255, 255, 255, 0.08);
      --hairline-strong: rgba(255, 255, 255, 0.14);
      --text: #F2F4F8;
      --text-muted: #8E95A6;
      --accent: #7C6CF6;
      --accent-hover: #8C7EF8;
      --accent-ring: rgba(124, 108, 246, 0.32);
      --danger-bg: rgba(239, 68, 68, 0.10);
      --danger-border: rgba(239, 68, 68, 0.28);
      --danger-text: #FCA5A5;
      --warn-bg: rgba(245, 158, 11, 0.10);
      --warn-border: rgba(245, 158, 11, 0.28);
      --warn-text: #FCD34D;
    }
    * { box-sizing: border-box; }
    html, body {
      margin: 0;
      padding: 0;
      min-height: 100%;
      background: var(--bg);
      color: var(--text);
      font-family: "Plus Jakarta Sans", -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
      -webkit-font-smoothing: antialiased;
      overflow-x: hidden;
    }
    body {
      min-height: 100dvh;
      display: flex;
      align-items: center;
      justify-content: center;
      padding: max(20px, env(safe-area-inset-top)) 16px max(24px, env(safe-area-inset-bottom));
      background-image: radial-gradient(640px 360px at 50% -10%, rgba(124, 108, 246, 0.09), transparent 70%);
    }
    .card {
      width: 100%;
      max-width: 392px;
      background: var(--surface);
      border: 1px solid var(--hairline);
      border-radius: 16px;
      padding: 28px 24px 24px;
      box-shadow: 0 20px 50px rgba(0, 0, 0, 0.45);
    }
    .brand {
      display: flex;
      align-items: center;
      gap: 10px;
      margin-bottom: 20px;
    }
    .brand-mark {
      width: 34px;
      height: 34px;
      border-radius: 10px;
      background: rgba(124, 108, 246, 0.12);
      border: 1px solid rgba(124, 108, 246, 0.28);
      display: inline-flex;
      align-items: center;
      justify-content: center;
      color: #A598FF;
      flex-shrink: 0;
    }
    .brand-name {
      font-size: 18px;
      font-weight: 700;
      letter-spacing: -0.02em;
      color: var(--text);
    }
    h1 {
      margin: 0 0 6px;
      font-size: 20px;
      font-weight: 600;
      letter-spacing: -0.02em;
      line-height: 1.3;
    }
    .subtitle {
      margin: 0 0 22px;
      font-size: 13.5px;
      line-height: 1.5;
      color: var(--text-muted);
    }
    label {
      display: block;
      font-size: 12.5px;
      font-weight: 500;
      color: var(--text-muted);
      margin-bottom: 8px;
    }
    .input-wrap {
      position: relative;
      display: flex;
      align-items: center;
      margin-bottom: 14px;
    }
    input {
      width: 100%;
      height: 46px;
      padding: 0 46px 0 14px;
      border-radius: 10px;
      border: 1px solid var(--hairline-strong);
      background: var(--surface-2);
      color: var(--text);
      font-family: inherit;
      font-size: 16px;
      outline: none;
      transition: border-color 0.15s ease, box-shadow 0.15s ease;
    }
    input::placeholder { color: #5C6374; }
    input:focus {
      border-color: var(--accent);
      box-shadow: 0 0 0 3px var(--accent-ring);
    }
    input:disabled { opacity: 0.6; }
    .eye-btn {
      position: absolute;
      right: 6px;
      width: 34px;
      height: 34px;
      border: 0;
      border-radius: 8px;
      background: transparent;
      color: var(--text-muted);
      display: inline-flex;
      align-items: center;
      justify-content: center;
      cursor: pointer;
    }
    .eye-btn:hover { color: var(--text); background: rgba(255, 255, 255, 0.05); }
    .submit-btn {
      width: 100%;
      height: 46px;
      border: 0;
      border-radius: 10px;
      background: var(--accent);
      color: #FFFFFF;
      font-family: inherit;
      font-size: 14.5px;
      font-weight: 600;
      cursor: pointer;
      display: inline-flex;
      align-items: center;
      justify-content: center;
      gap: 8px;
      transition: background 0.15s ease, opacity 0.15s ease;
    }
    .submit-btn:hover:not(:disabled) { background: var(--accent-hover); }
    .submit-btn:disabled { opacity: 0.55; cursor: not-allowed; }
    .alert {
      display: none;
      margin-bottom: 14px;
      padding: 11px 13px;
      border-radius: 10px;
      font-size: 13px;
      line-height: 1.45;
      border: 1px solid transparent;
    }
    .alert.show { display: block; }
    .alert.error {
      background: var(--danger-bg);
      border-color: var(--danger-border);
      color: var(--danger-text);
    }
    .alert.warn {
      background: var(--warn-bg);
      border-color: var(--warn-border);
      color: var(--warn-text);
    }
    .retry-btn {
      margin-top: 8px;
      padding: 6px 12px;
      border-radius: 8px;
      border: 1px solid var(--hairline-strong);
      background: var(--surface-2);
      color: var(--text);
      font-family: inherit;
      font-size: 12.5px;
      font-weight: 500;
      cursor: pointer;
    }
    .retry-btn:hover { border-color: var(--accent); }
    .local-note {
      display: none;
      margin-top: 16px;
      padding-top: 14px;
      border-top: 1px solid var(--hairline);
      font-size: 12.5px;
      color: var(--text-muted);
      text-align: center;
    }
    .local-note.show { display: block; }
    .local-note a {
      color: #A598FF;
      text-decoration: none;
      font-weight: 500;
    }
    .local-note a:hover { text-decoration: underline; }
    @media (max-width: 380px) {
      .card { padding: 24px 18px 20px; border-radius: 14px; }
    }
  </style>
</head>
<body>
  <main class="card" aria-labelledby="login-heading">
    <div class="brand">
      <span class="brand-mark" aria-hidden="true">
        <svg width="18" height="18" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">
          <path d="M12 3a6 6 0 0 0 9 9 9 9 0 1 1-9-9Z"/>
        </svg>
      </span>
      <span class="brand-name">Selen</span>
    </div>

    <h1 id="login-heading">Masuk ke konsol</h1>
    <p class="subtitle">Masukkan token akses untuk membuka Selen Web.</p>

    <div id="boot-alert" class="alert warn" role="alert"></div>

    <form id="login-form" novalidate>
      <label for="selen-token-input">Token akses</label>
      <div class="input-wrap">
        <input
          id="selen-token-input"
          name="token"
          type="password"
          placeholder="Masukkan token akses…"
          autocomplete="current-password"
          spellcheck="false"
          autocapitalize="off"
          autofocus
          required
        />
        <button id="toggle-eye" type="button" class="eye-btn" aria-label="Tampilkan token" title="Tampilkan token">
          <svg id="eye-icon" width="17" height="17" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round">
            <path d="M2.062 12.348a1 1 0 0 1 0-.696 10.75 10.75 0 0 1 19.876 0 1 1 0 0 1 0 .696 10.75 10.75 0 0 1-19.876 0"/>
            <circle cx="12" cy="12" r="3"/>
          </svg>
        </button>
      </div>

      <div id="form-error" class="alert error" role="alert"></div>

      <button id="submit-btn" type="submit" class="submit-btn">Masuk</button>
    </form>

    <div id="local-note" class="local-note">
      Akses langsung dari localhost aktif. <a id="local-link" href="/">Buka Selen</a>
    </div>
  </main>

  <script>
    (function () {
      var form = document.getElementById("login-form");
      var input = document.getElementById("selen-token-input");
      var submitBtn = document.getElementById("submit-btn");
      var toggleEye = document.getElementById("toggle-eye");
      var formError = document.getElementById("form-error");
      var bootAlert = document.getElementById("boot-alert");
      var localNote = document.getElementById("local-note");
      var localLink = document.getElementById("local-link");
      var params = new URLSearchParams(window.location.search);
      var rawNext = params.get("next") || "/";
      var safeNext = (rawNext.startsWith("/") && !rawNext.startsWith("//") && !rawNext.startsWith("/login")) ? rawNext : "/";
      if (localLink) localLink.setAttribute("href", safeNext);

      function showError(msg, allowRetry) {
        formError.textContent = msg;
        if (allowRetry) {
          var btn = document.createElement("button");
          btn.type = "button";
          btn.className = "retry-btn";
          btn.textContent = "Coba lagi";
          btn.onclick = function () { checkAuthBoot(); };
          formError.appendChild(document.createElement("br"));
          formError.appendChild(btn);
        }
        formError.classList.add("show");
      }

      function clearError() {
        formError.textContent = "";
        formError.classList.remove("show");
      }

      function showBootWarn(msg, allowRetry) {
        bootAlert.textContent = msg;
        if (allowRetry) {
          var btn = document.createElement("button");
          btn.type = "button";
          btn.className = "retry-btn";
          btn.textContent = "Coba lagi";
          btn.onclick = function () { checkAuthBoot(); };
          bootAlert.appendChild(document.createElement("br"));
          bootAlert.appendChild(btn);
        }
        bootAlert.classList.add("show");
      }

      async function checkAuthBoot() {
        bootAlert.textContent = "";
        bootAlert.classList.remove("show");
        try {
          var res = await fetch("/api/auth/me", { credentials: "include", cache: "no-store" });
          var data = await res.json().catch(function () { return null; });
          if (res.ok && data && data.authenticated) {
            if (data.isLocalhost && !data.sessionActive) {
              localNote.classList.add("show");
            } else {
              window.location.replace(safeNext);
            }
            return;
          }
          if (res.status === 403 || (data && data.configured === false)) {
            showBootWarn("Token akses web belum diatur di server (SELEN_WEBUI_TOKEN). Atur token lalu muat ulang halaman ini.", true);
            input.disabled = true;
            submitBtn.disabled = true;
            return;
          }
          if (res.status === 401) {
            input.disabled = false;
            submitBtn.disabled = false;
            return;
          }
          showBootWarn("Server mengembalikan respons tidak terduga (" + res.status + "). Silakan coba lagi.", true);
        } catch (e) {
          showBootWarn("Tidak dapat terhubung ke server Selen. Periksa koneksi lalu coba lagi.", true);
        }
      }

      toggleEye.addEventListener("click", function () {
        var visible = input.type === "text";
        input.type = visible ? "password" : "text";
        toggleEye.setAttribute("aria-label", visible ? "Tampilkan token" : "Sembunyikan token");
        toggleEye.setAttribute("title", visible ? "Tampilkan token" : "Sembunyikan token");
      });

      form.addEventListener("submit", async function (ev) {
        ev.preventDefault();
        clearError();
        var token = (input.value || "").trim();
        if (!token) {
          showError("Masukkan token akses terlebih dahulu.", false);
          input.focus();
          return;
        }
        submitBtn.disabled = true;
        input.disabled = true;
        submitBtn.textContent = "Memeriksa…";
        try {
          var res = await fetch("/api/auth/login", {
            method: "POST",
            credentials: "include",
            headers: { "Content-Type": "application/json" },
            body: JSON.stringify({ token: token })
          });
          var data = await res.json().catch(function () { return {}; });
          if (res.ok) {
            window.location.replace(safeNext);
            return;
          }
          if (res.status === 401) {
            showError("Token tidak valid. Periksa kembali token akses Anda.", false);
          } else if (res.status === 429) {
            showError((data && data.error) || "Terlalu banyak percobaan gagal. Tunggu sebentar lalu coba lagi.", false);
          } else if (res.status === 403) {
            showError((data && data.error) || "Token akses web belum diatur di server.", false);
          } else {
            showError((data && data.error) || ("Gagal masuk (kode " + res.status + "). Silakan coba lagi."), true);
          }
        } catch (e) {
          showError("Tidak dapat terhubung ke server. Periksa koneksi lalu coba lagi.", true);
        } finally {
          submitBtn.disabled = false;
          input.disabled = false;
          submitBtn.textContent = "Masuk";
        }
      });

      checkAuthBoot();
    })();
  </script>
</body>
</html>
"##;
