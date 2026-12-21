// Injetado em music.youtube.com pelo YTM Together.
// Lê o estado do player e o envia ao backend Rust; expõe comandos de controle.
(() => {
  if (window.top !== window.self || window.__ytmTogether) return;

  const invoke = (cmd, args) => window.__TAURI_INTERNALS__.invoke(cmd, args);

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
  setInterval(() => {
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
  }, 1000);

  const click = (sel) => {
    const el = document.querySelector(sel);
    if (el) el.click();
  };

  window.__ytmTogether = {
    play: () => video() && video().play(),
    pause: () => video() && video().pause(),
    toggle: () => click("ytmusic-player-bar #play-pause-button"),
    next: () => click("ytmusic-player-bar .next-button"),
    previous: () => click("ytmusic-player-bar .previous-button"),
    seek: (ms) => {
      const v = video();
      if (v) v.currentTime = ms / 1000;
    },
    snapshot,
  };
})();
