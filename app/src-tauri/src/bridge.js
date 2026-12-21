// Injetado em music.youtube.com pelo YTM Together.
// - Lê o estado do player e o envia ao backend Rust.
// - Mostra o painel da sala "Ouvir Juntos".
// - Quando você segue o host, faz o player acompanhar o alvo recebido.
(() => {
  if (window.top !== window.self || window.__ytmTogether) return;

  // Fora do YouTube Music (login do Google etc.) a janela não tem barra de
  // navegação: mostra só um botão para voltar, sem painel nem ponte.
  if (location.hostname !== "music.youtube.com") {
    const addBack = () => {
      const back = document.createElement("button");
      back.textContent = "← Voltar ao YouTube Music";
      Object.assign(back.style, {
        position: "fixed",
        left: "16px",
        bottom: "16px",
        zIndex: "2147483647",
        padding: "10px 16px",
        borderRadius: "20px",
        border: "none",
        background: "#ff0033",
        color: "#fff",
        fontWeight: "700",
        fontSize: "14px",
        fontFamily: "Roboto, Arial, sans-serif",
        cursor: "pointer",
        boxShadow: "0 4px 12px rgba(0,0,0,.5)",
      });
      back.addEventListener("click", () => {
        location.href = "https://music.youtube.com/";
      });
      document.body.append(back);
    };
    if (document.body) addBack();
    else document.addEventListener("DOMContentLoaded", addBack, { once: true });
    return;
  }

  // O YouTube Music pede confirmação ("Sair do site?") antes de sair da página,
  // o que travava a troca de faixa da sala. Este script roda antes dos scripts
  // da página, então impede que eles registrem esse aviso.
  const addListener = EventTarget.prototype.addEventListener;
  EventTarget.prototype.addEventListener = function (type, listener, options) {
    if (type === "beforeunload" && this === window) return;
    return addListener.call(this, type, listener, options);
  };
  Object.defineProperty(window, "onbeforeunload", { get: () => null, set: () => {}, configurable: false });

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

  // Playlist ou mix da página atual (`list=`), para quem segue abrir a mesma lista.
  const listId = () => {
    const list = new URLSearchParams(location.search).get("list");
    return list && /^[\w-]{1,64}$/.test(list) ? list : null;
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
      list_id: ad ? null : listId(),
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

  // ------------------------------------------------- seguir a sala

  let room = {
    connected: false,
    code: null,
    members: [],
    is_host: false,
    can_control: false,
    mode: "host",
    queue: [],
    error: null,
  };
  let target = null; // { video_id, duration_ms, playing, position_ms, at_local_ms, ... }

  const DRIFT_MS = 1500; // diferença tolerada antes de corrigir a posição
  const NAV_RETRY_MS = 15000; // espera antes de tentar abrir a mesma faixa de novo
  const CONVERGE_MS = 15000; // tempo para chegar a um alvo novo (recarregar, carregar)

  // Quem pode controlar aplica cada alvo novo uma vez e depois para de forçar,
  // para não desfazer o que a própria pessoa faz no player. Quem não pode
  // controlar é sempre puxado de volta para o alvo.
  let follow = { key: null, converged: false, deadline: 0 };
  const targetKey = (t) => (t ? [t.video_id, t.playing, t.position_ms, t.at_local_ms].join("|") : null);

  const expectedPosition = (t) =>
    t.playing ? t.position_ms + Math.max(0, Date.now() - t.at_local_ms) : t.position_ms;

  const navigateTo = (id, list) => {
    // A navegação recarrega a página, então a última tentativa fica guardada
    // na sessionStorage para não entrar em loop se a faixa não abrir.
    let lastNav = null;
    try {
      lastNav = JSON.parse(sessionStorage.getItem("ytmt.nav") || "null");
    } catch (_) {}
    if (lastNav && lastNav.id === id && Date.now() - lastNav.at < NAV_RETRY_MS) return;
    sessionStorage.setItem("ytmt.nav", JSON.stringify({ id, at: Date.now() }));
    log("abrindo a faixa da sala", id, list || "");
    let url = "https://music.youtube.com/watch?v=" + encodeURIComponent(id);
    if (list) url += "&list=" + encodeURIComponent(list);
    location.href = url;
  };

  // Os mixes do YouTube Music são gerados por janela: se cada um seguisse o
  // próprio "a seguir", cada um iria para uma música diferente. Quem não é o
  // host para um instante antes do fim e espera a próxima faixa da sala.
  const HOLD_BEFORE_END_MS = 2000; // o YouTube Music troca um pouco antes do fim real
  const HOLD_MAX_MS = 20000; // se a próxima não chegar, segue o próprio mix
  let hold = null; // { id, since, released }

  // Só espera enquanto a sala ainda está nessa faixa; quando a próxima chega,
  // o reconcile abre a nova.
  const holding = () =>
    !!hold &&
    !hold.released &&
    hold.id === videoId() &&
    !!target &&
    target.video_id === hold.id &&
    Date.now() - hold.since < HOLD_MAX_MS;

  const holdAtEnd = () => {
    if (!room.code || room.is_host || !target || isAd()) return;
    const v = video();
    const id = videoId();
    if (!v || !id || id !== target.video_id || !Number.isFinite(v.duration)) return;
    if (hold && hold.id === id) {
      if (!hold.released && Date.now() - hold.since >= HOLD_MAX_MS) {
        hold.released = true;
        log("a próxima da sala não chegou; seguindo o próprio mix");
        v.play().catch(() => {});
      }
      if (hold.released || v.paused) return;
    }
    const left = (v.duration - v.currentTime) * 1000;
    if (left > HOLD_BEFORE_END_MS) return;
    v.pause();
    if (!hold || hold.id !== id) {
      hold = { id, since: Date.now(), released: false };
      log("fim da faixa: esperando a próxima da sala");
    }
  };
  // `timeupdate` não sobe pelo DOM, mas a captura no documento o recebe.
  document.addEventListener("timeupdate", holdAtEnd, true);

  const reconcile = () => {
    if (!room.code || !target || !target.video_id) return;
    if (holding()) return; // esperando a próxima faixa da sala
    holdAtEnd();
    const enforce = !room.can_control;
    if (!enforce && follow.converged) return;
    if (isAd()) {
      // Espera o anúncio acabar, sem contar esse tempo.
      follow.deadline = Math.max(follow.deadline, Date.now() + 5000);
      return;
    }
    if (!enforce && Date.now() > follow.deadline) {
      follow.converged = true; // desistiu: a pessoa está no controle
      return;
    }
    const expected = expectedPosition(target);

    if (videoId() !== target.video_id) {
      // Se a faixa da sala está acabando, a próxima já vai chegar: não volta nela.
      const ending = target.duration_ms > 0 && expected >= target.duration_ms - 3000;
      if (!ending) navigateTo(target.video_id, target.list_id);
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
    const drift = Math.abs(current - expected);
    if (drift > DRIFT_MS) {
      const max = Number.isFinite(v.duration) ? v.duration * 1000 - 500 : expected;
      v.currentTime = Math.max(0, Math.min(expected, max)) / 1000;
    } else if (v.paused === !target.playing) {
      follow.converged = true;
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

  // -------------------------------------------------------- fila

  // Aceita link do YouTube Music/YouTube ou o ID puro.
  const parseVideoId = (text) => {
    const s = (text || "").trim();
    if (/^[\w-]{11}$/.test(s)) return s;
    const m = /(?:[?&]v=|youtu\.be\/|\/shorts\/|\/embed\/)([\w-]{11})/.exec(s);
    return m ? m[1] : null;
  };

  const decodeEntities = (s) =>
    s.replace(/&(#x[0-9a-f]+|#\d+|amp|quot|lt|gt|apos);/gi, (_, e) => {
      const named = { amp: "&", quot: '"', lt: "<", gt: ">", apos: "'" };
      if (named[e.toLowerCase()]) return named[e.toLowerCase()];
      const code = e[1].toLowerCase() === "x" ? parseInt(e.slice(2), 16) : parseInt(e.slice(1), 10);
      return Number.isFinite(code) ? String.fromCodePoint(code) : "";
    });

  // Nome e artista vêm das metatags da própria página da música (mesma origem).
  // A duração só é conhecida quando a música toca.
  const fetchTrack = async (id) => {
    const r = await fetch("/watch?v=" + encodeURIComponent(id), { credentials: "omit" });
    if (!r.ok) throw new Error("não consegui abrir essa música");
    const html = await r.text();
    const meta = (prop) => {
      const m = new RegExp('<meta property="' + prop + '" content="([^"]*)"').exec(html);
      return m ? decodeEntities(m[1]).trim() : "";
    };
    const title = meta("og:title");
    const artist = meta("og:description");
    if (!title || (title === "YouTube Music" && !artist)) throw new Error("não encontrei essa música");
    return { video_id: id, title: clip(title), artist: clip(artist), duration_ms: 0 };
  };

  // "Tocar a seguir" e "Adicionar à fila" do próprio YouTube Music também vão
  // para a fila da sala, para todos verem. A ação normal do site continua.
  const queueAddFromMenu = (event) => {
    if (!room.code) return;
    const item = event
      .composedPath()
      .find((n) => n && n.tagName && /MENU-SERVICE-ITEM-RENDERER$/.test(n.tagName));
    if (!item) return;
    const data = item.data || (item.__data && item.__data.data);
    const endpoint = data && data.serviceEndpoint && data.serviceEndpoint.queueAddEndpoint;
    if (!endpoint) return;
    const queued = endpoint.queueTarget || {};
    const next = endpoint.queueInsertPosition === "INSERT_AFTER_CURRENT_VIDEO";
    if (!queued.videoId || !/^[\w-]{1,32}$/.test(queued.videoId)) {
      if (ui) ui.setStatus("Na fila da sala entram só músicas, não álbuns ou playlists", true);
      return;
    }
    fetchTrack(queued.videoId)
      .then((track) => invoke("room_enqueue", { track, next }).then(() => track))
      .then((track) => {
        log(next ? "tocar a seguir na sala:" : "na fila da sala:", track.title);
        if (ui) ui.setStatus(`"${track.title}" ${next ? "toca a seguir" : "entrou na fila"} da sala`);
      })
      .catch((e) => {
        console.warn("[ytm-together]", e);
        if (ui) ui.setStatus(String(e && e.message ? e.message : e), true);
      });
  };
  document.addEventListener("click", queueAddFromMenu, true);

  // ------------------------------------------------- som de mensagem

  const chatSoundOn = () => localStorage.getItem("ytmt.chatSound") !== "off";

  // "Plim" curto de duas notas, gerado na hora (sem arquivo de áudio).
  let audioCtx = null;
  const chime = () => {
    try {
      audioCtx = audioCtx || new AudioContext();
      if (audioCtx.state === "suspended") audioCtx.resume();
      const t0 = audioCtx.currentTime;
      [
        [880, 0],
        [1318.5, 0.11],
      ].forEach(([freq, delay]) => {
        const osc = audioCtx.createOscillator();
        const gain = audioCtx.createGain();
        osc.type = "sine";
        osc.frequency.value = freq;
        const start = t0 + delay;
        gain.gain.setValueAtTime(0, start);
        gain.gain.linearRampToValueAtTime(0.18, start + 0.015);
        gain.gain.exponentialRampToValueAtTime(0.0001, start + 0.35);
        osc.connect(gain).connect(audioCtx.destination);
        osc.start(start);
        osc.stop(start + 0.4);
      });
    } catch (e) {
      console.warn("[ytm-together] som de mensagem:", e);
    }
  };

  let ui = null;

  const buildPanel = () => {
    const toggle = el(
      "button",
      {
        position: "fixed",
        left: "16px", // à direita, cobria o controle de volume do player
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
      left: "16px",
      bottom: "140px",
      zIndex: "10000",
      width: "320px",
      maxHeight: "calc(100vh - 180px)",
      overflowY: "auto",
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
      if (panel.style.display === "block") {
        unread = 0;
        render();
        ui.chatList.scrollTop = ui.chatList.scrollHeight;
      }
    });

    const title = el("div", { fontSize: "16px", fontWeight: "700", marginBottom: "8px" }, "Ouvir Juntos");
    const status = el("div", { minHeight: "18px", margin: "6px 0", fontSize: "13px" });

    // Fora de sala
    const outView = el("div");
    const name = input("Seu nome", "ytmt.name", "");
    const create = el("button", buttonStyle, "Criar sala");
    // Quem cria a sala hospeda no próprio PC; para entrar, basta o IP de quem criou.
    const server = input("IP de quem criou a sala (ex.: 26.12.34.56)", "ytmt.host", "");
    const code = input("Código da sala (ex.: ABC234)", null, "");
    const join = el("button", ghostButton, "Entrar na sala");
    outView.append(
      el("div", { color: "#aaa", fontSize: "12px" }, "Seu nome"),
      name,
      create,
      el("div", { color: "#aaa", fontSize: "12px", margin: "10px 0 2px" }, "ou entre na sala de um amigo"),
      server,
      code,
      join
    );

    // Em sala
    const inView = el("div", { display: "none" });
    const codeLabel = el("div", { fontSize: "26px", fontWeight: "700", letterSpacing: "3px", margin: "4px 0" });
    const copy = el("button", ghostButton, "Copiar código");
    // Só para quem hospeda: o IP que os amigos digitam para entrar.
    const hostBox = el("div", {
      display: "none",
      margin: "8px 0",
      padding: "8px 10px",
      borderRadius: "8px",
      background: "#1d1d1d",
      fontSize: "13px",
    });
    const hostList = el("div", { fontWeight: "700", margin: "4px 0", userSelect: "text" });
    const copyIp = el("button", { ...ghostButton, margin: "4px 0 0" }, "Copiar IP");
    hostBox.append(
      el("div", { color: "#aaa", fontSize: "12px" }, "Seus amigos entram com o código e este IP:"),
      hostList,
      copyIp
    );
    copyIp.addEventListener("click", () => {
      const ip = ((room.host_addresses || [])[0] || "").split(" ")[0];
      if (!ip) return;
      navigator.clipboard.writeText(ip).then(
        () => setStatus("IP copiado!"),
        () => setStatus("Não consegui copiar", true)
      );
    });
    const role = el("div", { color: "#aaa", margin: "6px 0" });

    // Quem controla (o host escolhe)
    const modeRow = el("div", { display: "flex", gap: "6px", margin: "4px 0" });
    const pill = { ...ghostButton, width: "50%", fontSize: "13px", padding: "7px" };
    const modeHost = el("button", pill, "Só o host");
    const modeAll = el("button", pill, "Todos");
    modeRow.append(modeHost, modeAll);
    const modeBox = el("div");
    modeBox.append(el("div", { color: "#aaa", fontSize: "12px", marginTop: "8px" }, "Quem controla a música"), modeRow);

    const members = el("ul", { listStyle: "none", padding: "0", margin: "6px 0", maxHeight: "150px", overflowY: "auto" });

    // Fila
    const queueTitle = el("div", { fontWeight: "700", marginTop: "12px" }, "Fila");
    const queueEmpty = el(
      "div",
      { color: "#888", fontSize: "12px", margin: "4px 0" },
      "Vazia: a sala segue o \"a seguir\" do host."
    );
    const queueList = el("ol", { padding: "0 0 0 20px", margin: "6px 0", maxHeight: "200px", overflowY: "auto" });
    const link = input("Cole o link de uma música", null, "");
    const enqueue = el("button", buttonStyle, "Adicionar à fila");
    const playNext = el("button", ghostButton, "⏭ Tocar a próxima da fila");
    const hint = el(
      "div",
      { color: "#888", fontSize: "11px" },
      "No YouTube Music: ⋮ na música → Compartilhar → Copiar link."
    );

    const leave = el("button", { ...ghostButton, marginTop: "12px" }, "Sair da sala");
    // Votação para pular (qualquer um vota; com a maioria, pula)
    const voteSkip = el("button", { ...ghostButton, marginTop: "6px" }, "👎 Votar para pular");

    // Chat
    const chatTitle = el("div", {
      display: "flex",
      justifyContent: "space-between",
      alignItems: "center",
      fontWeight: "700",
      marginTop: "12px",
    });
    const soundToggle = el("button", {
      border: "none",
      background: "none",
      color: "#fff",
      cursor: "pointer",
      fontSize: "15px",
      padding: "0 4px",
    });
    const paintSound = () => {
      soundToggle.textContent = chatSoundOn() ? "🔔" : "🔕";
      soundToggle.title = chatSoundOn() ? "Som de mensagem ligado (clique para desligar)" : "Som de mensagem desligado (clique para ligar)";
    };
    soundToggle.addEventListener("click", () => {
      localStorage.setItem("ytmt.chatSound", chatSoundOn() ? "off" : "on");
      paintSound();
      if (chatSoundOn()) chime(); // amostra do som
    });
    paintSound();
    chatTitle.append(el("span", null, "Chat"), soundToggle);
    const chatList = el("div", {
      maxHeight: "160px",
      overflowY: "auto",
      margin: "6px 0",
      padding: "6px 8px",
      borderRadius: "8px",
      background: "#1d1d1d",
      fontSize: "13px",
      lineHeight: "1.35",
      wordBreak: "break-word",
    });
    const chatRow = el("div", { display: "flex", gap: "6px", alignItems: "center" });
    const chatInput = input("Mensagem", null, "");
    chatInput.maxLength = 500;
    const chatSend = el("button", { ...buttonStyle, width: "auto", padding: "8px 14px" }, "Enviar");
    chatRow.append(chatInput, chatSend);

    inView.append(
      codeLabel,
      copy,
      hostBox,
      role,
      modeBox,
      members,
      voteSkip,
      queueTitle,
      queueEmpty,
      queueList,
      playNext,
      link,
      enqueue,
      hint,
      chatTitle,
      chatList,
      chatRow,
      leave
    );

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
      localStorage.setItem("ytmt.host", server.value.trim());
      localStorage.setItem("ytmt.name", name.value.trim());
    };

    create.addEventListener("click", () => {
      saveFields();
      busy(invoke("room_create", { name: name.value }), "Criando a sala...");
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

    const report_ = (p) => p.catch((e) => setStatus(String(e), true));
    modeHost.addEventListener("click", () => report_(invoke("room_set_mode", { mode: "host" })));
    modeAll.addEventListener("click", () => report_(invoke("room_set_mode", { mode: "everyone" })));
    playNext.addEventListener("click", () => report_(invoke("room_play_next")));
    enqueue.addEventListener("click", async () => {
      const id = parseVideoId(link.value);
      if (!id) {
        setStatus("Link inválido: cole o link de uma música do YouTube Music", true);
        return;
      }
      enqueue.disabled = true;
      setStatus("Buscando a música...");
      try {
        const track = await fetchTrack(id);
        await invoke("room_enqueue", { track });
        link.value = "";
        setStatus(`"${track.title}" entrou na fila`);
      } catch (e) {
        setStatus(String(e && e.message ? e.message : e), true);
      } finally {
        enqueue.disabled = false;
      }
    });

    voteSkip.addEventListener("click", () => report_(invoke("room_vote_skip")));
    const sendChat = () => {
      const text = chatInput.value.trim();
      if (!text) return;
      invoke("room_chat", { text }).then(
        () => (chatInput.value = ""),
        (e) => setStatus(String(e), true)
      );
    };
    chatSend.addEventListener("click", sendChat);
    // O `input` já impede que as teclas cheguem ao YouTube Music; o Enter envia.
    chatInput.addEventListener("keydown", (e) => {
      if (e.key === "Enter") sendChat();
    });

    ui = {
      toggle,
      hostBox,
      hostList,
      panel,
      outView,
      inView,
      codeLabel,
      role,
      modeBox,
      modeHost,
      modeAll,
      members,
      voteSkip,
      queueEmpty,
      queueList,
      playNext,
      chatList,
      setStatus,
    };
    render();
  };

  const queueItem = (item) => {
    const li = el("li", { padding: "4px 0", fontSize: "13px" });
    const text = el("span");
    text.append(
      el("span", { fontWeight: "600" }, item.track.title),
      el("span", { color: "#aaa" }, (item.track.artist ? " — " + item.track.artist : "") + " · por " + item.added_by_name)
    );
    li.append(text);
    if (item.added_by === room.you || room.is_host) {
      const remove = el(
        "button",
        { marginLeft: "6px", border: "none", background: "none", color: "#ff6b6b", cursor: "pointer", fontSize: "13px" },
        "✕"
      );
      remove.title = "Tirar da fila";
      remove.addEventListener("click", () =>
        invoke("room_remove", { itemId: item.id }).catch((e) => ui.setStatus(String(e), true))
      );
      li.append(remove);
    }
    return li;
  };

  const render = () => {
    if (!ui) return;
    const inRoom = !!room.code;
    ui.outView.style.display = inRoom ? "none" : "block";
    ui.inView.style.display = inRoom ? "block" : "none";
    ui.toggle.textContent = inRoom
      ? `👥 Sala · ${room.members.length}` + (unread ? ` · 💬 ${unread}` : "")
      : "👥 Sala";
    if (room.error) ui.setStatus(room.error, true);
    if (!inRoom) return;

    ui.codeLabel.textContent = room.code;
    const addrs = room.host_addresses || [];
    ui.hostBox.style.display = addrs.length ? "block" : "none";
    ui.hostList.replaceChildren(...addrs.map((a) => el("div", null, a)));
    const everyone = room.mode === "everyone";
    ui.role.textContent = room.is_host
      ? everyone
        ? "Você é o host. Todos podem trocar, pausar e pular."
        : "Você é o host: todos ouvem o que você tocar."
      : everyone
        ? "Todos controlam: você pode trocar, pausar e pular."
        : "Seguindo o host. Ele controla a música.";

    // Só o host muda o modo; os outros veem qual está valendo.
    for (const [btn, on] of [
      [ui.modeHost, !everyone],
      [ui.modeAll, everyone],
    ]) {
      btn.style.background = on ? "#fff" : "#333";
      btn.style.color = on ? "#000" : "#fff";
      btn.disabled = !room.is_host;
      btn.style.cursor = room.is_host ? "pointer" : "default";
    }

    ui.members.replaceChildren(
      ...room.members.map((m) => {
        const you = m.id === room.you ? " (você)" : "";
        return el("li", { padding: "4px 0" }, `${m.is_host ? "👑 " : "🎧 "}${m.name}${you}`);
      })
    );

    const queue = room.queue || [];
    ui.queueEmpty.style.display = queue.length ? "none" : "block";
    ui.queueList.replaceChildren(...queue.map(queueItem));
    ui.playNext.style.display = room.can_control && queue.length ? "block" : "none";

    const votes = room.skip_votes || [];
    const voted = votes.includes(room.you);
    ui.voteSkip.textContent = votes.length
      ? `👎 Pular: ${votes.length} de ${room.skip_needed} votos` + (voted ? " (você votou)" : "")
      : "👎 Votar para pular";
    ui.voteSkip.disabled = voted;
    ui.voteSkip.style.opacity = voted ? "0.6" : "1";

    const chat = room.chat || [];
    const atBottom = ui.chatList.scrollHeight - ui.chatList.scrollTop - ui.chatList.clientHeight < 30;
    ui.chatList.replaceChildren(
      ...(chat.length
        ? chat.map((c) => {
            const line = el("div", { padding: "2px 0" });
            const who = c.from === room.you ? "você" : c.name;
            line.append(el("span", { fontWeight: "700", color: c.from === room.you ? "#9ecbff" : "#fff" }, who + ": "), el("span", null, c.text));
            return line;
          })
        : [el("div", { color: "#888" }, "Nenhuma mensagem ainda.")])
    );
    if (atBottom) ui.chatList.scrollTop = ui.chatList.scrollHeight;
  };

  // Mensagens que chegaram com o painel fechado (desde que a página abriu).
  let unread = 0;
  let chatTotal = null;

  // A sala votou para pular e a fila está vazia: o host pula no próprio player,
  // e a próxima do "a seguir" vai para todos.
  const skipTrack = () => {
    const next = document.querySelector("ytmusic-player-bar .next-button");
    if (next) {
      next.click();
    } else {
      const player = document.getElementById("movie_player");
      if (player && player.nextVideo) player.nextVideo();
    }
    if (ui) ui.setStatus("A sala votou: pulando a música");
  };

  // ------------------------------------------------- chamados pelo Rust

  window.__ytmTogether = {
    onRoom(view) {
      const gotControl = view && view.can_control && !room.can_control;
      room = view || room;
      if (gotControl) last = null; // força o envio imediato do player
      // O histórico guarda só as últimas 50; `chat_total` conta todas.
      const chat = room.chat || [];
      const total = room.chat_total || 0;
      if (chatTotal !== null && total > chatTotal) {
        const fresh = chat.slice(Math.max(0, chat.length - (total - chatTotal)));
        const fromOthers = fresh.filter((c) => c.from !== room.you).length;
        if (fromOthers) {
          if (chatSoundOn()) chime();
          if (ui && ui.panel.style.display === "none") unread += fromOthers;
        }
      }
      chatTotal = total;
      render();
    },
    onSkip: skipTrack,
    onTarget(t) {
      target = t;
      const key = targetKey(t);
      if (key !== follow.key) {
        follow = { key, converged: false, deadline: Date.now() + CONVERGE_MS };
      }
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
