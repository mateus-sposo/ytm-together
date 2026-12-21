// Injetado em music.youtube.com pelo YTM Together.
// - Lê o estado do player e o envia ao backend Rust.
// - Mostra o painel da sala "Ouvir Juntos".
// - Quando você segue o host, faz o player acompanhar o alvo recebido.
(() => {
  if (window.top !== window.self || window.__ytmTogether) return;

  const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args);
  const log = (...a) => console.log("[ytm-together]", ...a);

  // ---------------------------------------------------------------- player

  // Mesmos limites aplicados no Rust: textos longos demais são recusados lá,
  // então cortamos aqui antes de enviar.
  const MAX_TEXT = 300;
  const clip = (s) => (s || "").slice(0, MAX_TEXT);

  const video = () => document.querySelector("video");
  const moviePlayer = () => document.getElementById("movie_player");

  // O player do YouTube marca anúncios com a classe `ad-showing`.
  const isAd = () => {
    const p = moviePlayer();
    return !!(p && (p.classList.contains("ad-showing") || p.classList.contains("ad-interrupting")));
  };

  const videoId = () => {
    const p = moviePlayer();
    try {
      const id = p && typeof p.getVideoData === "function" && p.getVideoData().video_id;
      if (id) return id;
    } catch (_) {}
    const m = /[?&]v=([\w-]{6,20})/.exec(location.search);
    return m ? m[1] : null;
  };

  const snapshot = () => {
    const meta = navigator.mediaSession && navigator.mediaSession.metadata;
    const v = video();
    if (!meta || !v || !meta.title) return null;
    // Durante a troca de faixa o ID já é o novo, mas o título ainda é o antigo
    // e a duração fica zerada. Espera o carregamento terminar.
    if (!(v.duration > 0) || v.readyState < 1) return null;
    const art = (meta.artwork || []).slice(-1)[0];
    const ad = isAd();
    return {
      video_id: ad ? null : videoId(),
      is_ad: ad,
      title: clip(meta.title),
      artist: clip(meta.artist),
      album: clip(meta.album),
      artwork_url: art ? clip(art.src) : null,
      playing: !v.paused,
      position_ms: Math.floor(v.currentTime * 1000),
      // Transmissões ao vivo têm duração infinita, e Infinity viraria null no JSON.
      duration_ms: Number.isFinite(v.duration) ? Math.floor(v.duration * 1000) : 0,
    };
  };

  // Envia quando muda a faixa ou play/pause, e a posição a cada 5 s.
  let last = null;
  let lastSent = 0;
  const report = () => {
    const s = snapshot();
    if (!s) return;
    const changed =
      !last ||
      last.video_id !== s.video_id ||
      last.title !== s.title ||
      last.playing !== s.playing ||
      last.is_ad !== s.is_ad;
    const now = Date.now();
    if (changed || now - lastSent > 5000) {
      last = s;
      lastSent = now;
      invoke("player_update", { state: s }).catch((e) => console.warn("[ytm-together]", e));
    }
  };

  // ------------------------------------------------- seguir o host (membros)

  let room = { connected: false, code: null, members: [], is_host: false, error: null };
  let target = null; // { video_id, duration_ms, playing, position_ms, at_local_ms, ... }

  const DRIFT_MS = 1500; // diferença tolerada antes de corrigir a posição
  const NAV_RETRY_MS = 15000; // espera antes de tentar abrir a mesma faixa de novo

  const expectedPosition = (t) =>
    t.playing ? t.position_ms + Math.max(0, Date.now() - t.at_local_ms) : t.position_ms;

  const navigateTo = (id) => {
    // A navegação recarrega a página, então a última tentativa fica guardada
    // na sessionStorage para não entrar em loop se a faixa não abrir.
    let lastNav = null;
    try {
      lastNav = JSON.parse(sessionStorage.getItem("ytmt.nav") || "null");
    } catch (_) {}
    if (lastNav && lastNav.id === id && Date.now() - lastNav.at < NAV_RETRY_MS) return;
    sessionStorage.setItem("ytmt.nav", JSON.stringify({ id, at: Date.now() }));
    log("abrindo a faixa do host", id);
    location.href = "https://music.youtube.com/watch?v=" + encodeURIComponent(id);
  };

  const reconcile = () => {
    if (!room.code || room.is_host || !target || !target.video_id) return;
    if (isAd()) return; // espera o anúncio acabar
    const expected = expectedPosition(target);

    if (videoId() !== target.video_id) {
      // Se a faixa do host está acabando, a próxima já vai chegar: não volta nela.
      const ending = target.duration_ms > 0 && expected >= target.duration_ms - 3000;
      if (!ending) navigateTo(target.video_id);
      return;
    }

    const v = video();
    if (!v || v.readyState < 1) return;
    if (target.playing && v.paused) {
      v.play().catch(() => {});
    } else if (!target.playing && !v.paused) {
      v.pause();
    }
    const current = v.currentTime * 1000;
    if (Math.abs(current - expected) > DRIFT_MS) {
      const max = Number.isFinite(v.duration) ? v.duration * 1000 - 500 : expected;
      v.currentTime = Math.max(0, Math.min(expected, max)) / 1000;
    }
  };

  setInterval(() => {
    report();
    reconcile();
  }, 1000);

  // ------------------------------------------------------------- painel

  const el = (tag, style, text) => {
    const e = document.createElement(tag);
    if (style) Object.assign(e.style, style);
    if (text != null) e.textContent = text;
    return e;
  };

  const inputStyle = {
    width: "100%",
    boxSizing: "border-box",
    padding: "8px 10px",
    margin: "4px 0",
    borderRadius: "8px",
    border: "1px solid #444",
    background: "#1d1d1d",
    color: "#fff",
    fontSize: "14px",
  };
  const buttonStyle = {
    width: "100%",
    padding: "9px",
    margin: "4px 0",
    borderRadius: "18px",
    border: "none",
    background: "#fff",
    color: "#000",
    fontWeight: "600",
    fontSize: "14px",
    cursor: "pointer",
  };
  const ghostButton = { ...buttonStyle, background: "#333", color: "#fff" };

  const input = (placeholder, storageKey, fallback) => {
    const i = el("input", inputStyle);
    i.placeholder = placeholder;
    i.value = (storageKey && localStorage.getItem(storageKey)) || fallback || "";
    // Não deixa os atalhos do YouTube Music (espaço, setas...) pegarem a digitação.
    for (const ev of ["keydown", "keyup", "keypress"]) {
      i.addEventListener(ev, (e) => e.stopPropagation());
    }
    if (storageKey) i.addEventListener("change", () => localStorage.setItem(storageKey, i.value.trim()));
    return i;
  };

  let ui = null;

  const buildPanel = () => {
    const toggle = el(
      "button",
      {
        position: "fixed",
        right: "20px",
        bottom: "90px",
        zIndex: "10000",
        padding: "10px 16px",
        borderRadius: "20px",
        border: "none",
        background: "#ff0033",
        color: "#fff",
        fontWeight: "700",
        fontSize: "14px",
        cursor: "pointer",
        boxShadow: "0 4px 12px rgba(0,0,0,.5)",
      },
      "👥 Sala"
    );
    const panel = el("div", {
      position: "fixed",
      right: "20px",
      bottom: "140px",
      zIndex: "10000",
      width: "290px",
      padding: "16px",
      borderRadius: "14px",
      background: "#121212",
      color: "#fff",
      fontFamily: "Roboto, Arial, sans-serif",
      fontSize: "14px",
      boxShadow: "0 8px 24px rgba(0,0,0,.6)",
      border: "1px solid #333",
      display: "none",
    });
    toggle.addEventListener("click", () => {
      panel.style.display = panel.style.display === "none" ? "block" : "none";
    });

    const title = el("div", { fontSize: "16px", fontWeight: "700", marginBottom: "8px" }, "Ouvir Juntos");
    const status = el("div", { minHeight: "18px", margin: "6px 0", fontSize: "13px" });

    // Fora de sala
    const outView = el("div");
    const server = input("ws://IP-DO-HOST:7878/ws", "ytmt.server", "ws://127.0.0.1:7878/ws");
    const name = input("Seu nome", "ytmt.name", "");
    const create = el("button", buttonStyle, "Criar sala");
    const code = input("Código da sala (ex.: ABC234)", null, "");
    const join = el("button", ghostButton, "Entrar na sala");
    outView.append(
      el("div", { color: "#aaa", fontSize: "12px" }, "Servidor"),
      server,
      el("div", { color: "#aaa", fontSize: "12px", marginTop: "6px" }, "Seu nome"),
      name,
      create,
      el("div", { color: "#aaa", fontSize: "12px", margin: "10px 0 2px" }, "ou entre na sala de um amigo"),
      code,
      join
    );

    // Em sala
    const inView = el("div", { display: "none" });
    const codeLabel = el("div", { fontSize: "26px", fontWeight: "700", letterSpacing: "3px", margin: "4px 0" });
    const copy = el("button", ghostButton, "Copiar código");
    const role = el("div", { color: "#aaa", margin: "6px 0" });
    const members = el("ul", { listStyle: "none", padding: "0", margin: "6px 0", maxHeight: "180px", overflowY: "auto" });
    const leave = el("button", ghostButton, "Sair da sala");
    inView.append(codeLabel, copy, role, members, leave);

    panel.append(title, outView, inView, status);
    document.body.append(toggle, panel);

    const setStatus = (text, isError) => {
      status.textContent = text || "";
      status.style.color = isError ? "#ff6b6b" : "#aaa";
    };

    const busy = (promise, doing) => {
      setStatus(doing);
      for (const b of [create, join]) b.disabled = true;
      return promise
        .then(() => setStatus(""))
        .catch((e) => setStatus(String(e), true))
        .finally(() => {
          for (const b of [create, join]) b.disabled = false;
        });
    };

    const saveFields = () => {
      localStorage.setItem("ytmt.server", server.value.trim());
      localStorage.setItem("ytmt.name", name.value.trim());
    };

    create.addEventListener("click", () => {
      saveFields();
      busy(invoke("room_create", { server: server.value, name: name.value }), "Conectando...");
    });
    join.addEventListener("click", () => {
      saveFields();
      busy(
        invoke("room_join", { server: server.value, code: code.value, name: name.value }),
        "Conectando..."
      );
    });
    leave.addEventListener("click", () => invoke("room_leave").catch((e) => setStatus(String(e), true)));
    copy.addEventListener("click", () => {
      if (!room.code) return;
      navigator.clipboard.writeText(room.code).then(
        () => setStatus("Código copiado!"),
        () => setStatus("Não consegui copiar", true)
      );
    });

    ui = { toggle, outView, inView, codeLabel, role, members, setStatus };
    render();
  };

  const render = () => {
    if (!ui) return;
    const inRoom = !!room.code;
    ui.outView.style.display = inRoom ? "none" : "block";
    ui.inView.style.display = inRoom ? "block" : "none";
    ui.toggle.textContent = inRoom ? `👥 Sala · ${room.members.length}` : "👥 Sala";
    if (room.error) ui.setStatus(room.error, true);
    if (!inRoom) return;

    ui.codeLabel.textContent = room.code;
    ui.role.textContent = room.is_host
      ? "Você é o host: todos ouvem o que você tocar."
      : "Seguindo o host. Ele controla a música.";
    ui.members.replaceChildren(
      ...room.members.map((m) => {
        const you = m.id === room.you ? " (você)" : "";
        return el("li", { padding: "4px 0" }, `${m.is_host ? "👑 " : "🎧 "}${m.name}${you}`);
      })
    );
  };

  // ------------------------------------------------- chamados pelo Rust

  window.__ytmTogether = {
    onRoom(view) {
      const becameHost = view && view.is_host && !room.is_host;
      room = view || room;
      if (becameHost) last = null; // força o envio imediato do player
      render();
    },
    onTarget(t) {
      target = t;
      if (t) reconcile();
    },
    snapshot,
  };

  const start = () => {
    buildPanel();
    // Ao carregar (ou recarregar ao trocar de faixa), recupera a sala e o alvo.
    invoke("room_status")
      .then(([view, t]) => {
        window.__ytmTogether.onRoom(view);
        window.__ytmTogether.onTarget(t);
      })
      .catch((e) => console.warn("[ytm-together]", e));
  };
  if (document.body) start();
  else document.addEventListener("DOMContentLoaded", start, { once: true });
})();
