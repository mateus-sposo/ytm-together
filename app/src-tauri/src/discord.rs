//! Discord Rich Presence: mostra no perfil do Discord o que está tocando.
//!
//! A conexão com o Discord (IPC local) fica numa thread própria, para que um
//! Discord fechado ou lento nunca trave o player. A thread só guarda o estado
//! **mais recente** do player: atualizações antigas são descartadas, então a
//! memória usada não cresce mesmo se o Discord parar de responder.

use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use discord_rich_presence::activity::{
    Activity, ActivityType, Assets, Button, StatusDisplayType, Timestamps,
};
use discord_rich_presence::{DiscordIpc, DiscordIpcClient};

use crate::player::NowPlaying;

/// Intervalo entre tentativas de conectar quando o Discord está fechado.
const RETRY_EVERY: Duration = Duration::from_secs(15);
/// Diferença de posição, em ms, a partir da qual a barra de tempo é reenviada.
const SEEK_TOLERANCE_MS: i64 = 2_000;
/// Limites de tamanho do Discord para textos e links.
const MAX_TEXT: usize = 128;
const MAX_IMAGE_URL: usize = 256;

/// O que deve aparecer no Discord.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Desired {
    Clear,
    Show(Shown),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub title: String,
    pub artist: String,
    pub image_url: Option<String>,
    pub video_id: Option<String>,
    pub playing: bool,
    /// Início e fim da faixa em ms Unix; só quando está tocando.
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
}

/// Converte o estado do player no que deve aparecer no Discord.
/// `friends` é quantos amigos estão na sala com você (0 = fora de sala).
pub fn desired(now: Option<&NowPlaying>, friends: usize, now_ms: i64) -> Desired {
    let Some(np) = now else { return Desired::Clear };
    if np.is_ad {
        return Desired::Clear;
    }
    let (start_ms, end_ms) = if np.playing {
        let start = now_ms - np.position_ms as i64;
        let end = (np.duration_ms > 0).then(|| start + np.duration_ms as i64);
        (Some(start), end)
    } else {
        (None, None)
    };
    let artist = match friends {
        0 => np.artist.clone(),
        1 => format!("{} · com 1 amigo", np.artist),
        n => format!("{} · com {n} amigos", np.artist),
    };
    Desired::Show(Shown {
        title: fit(&np.title),
        artist: fit(&artist),
        image_url: np
            .artwork_url
            .clone()
            .filter(|u| u.starts_with("https://") && u.len() <= MAX_IMAGE_URL),
        video_id: np.video_id.clone(),
        playing: np.playing,
        start_ms,
        end_ms,
    })
}

/// Decide se vale mandar uma atualização ao Discord, que limita a frequência.
/// A posição avança sozinha na barra do Discord, então só um salto (seek)
/// maior que a tolerância conta como mudança.
pub fn needs_update(sent: Option<&Desired>, next: &Desired) -> bool {
    match (sent, next) {
        (None, _) => true,
        (Some(Desired::Show(a)), Desired::Show(b)) => {
            let same_track = a.title == b.title
                && a.artist == b.artist
                && a.video_id == b.video_id
                && a.image_url == b.image_url
                && a.playing == b.playing;
            let jumped = match (a.start_ms, b.start_ms) {
                (Some(x), Some(y)) => (x - y).abs() > SEEK_TOLERANCE_MS,
                (x, y) => x.is_some() != y.is_some(),
            };
            !same_track || jumped
        }
        (Some(a), b) => a != b,
    }
}

/// O Discord exige textos com 2 a 128 caracteres.
fn fit(s: &str) -> String {
    let s = s.trim();
    let mut out: String = if s.chars().count() > MAX_TEXT {
        s.chars().take(MAX_TEXT - 1).chain(['…']).collect()
    } else {
        s.to_owned()
    };
    while out.chars().count() < 2 {
        // Caractere em branco que o Discord não remove.
        out.push('\u{2800}');
    }
    out
}

fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

#[derive(Default)]
struct Slot {
    /// Estado mais recente ainda não visto pela thread.
    pending: Option<Option<NowPlaying>>,
    /// Novo número de amigos na sala, se mudou.
    friends: Option<usize>,
    shutdown: bool,
}

#[derive(Default)]
struct Shared {
    slot: Mutex<Slot>,
    wake: Condvar,
}

/// Dono da thread do Discord. Ao ser descartado, limpa o status e espera a
/// thread terminar.
pub struct Discord {
    shared: Arc<Shared>,
    thread: Option<JoinHandle<()>>,
}

impl Discord {
    pub fn start(client_id: String) -> std::io::Result<Self> {
        let shared = Arc::new(Shared::default());
        let worker = Arc::clone(&shared);
        let thread = std::thread::Builder::new()
            .name("discord-rpc".into())
            .spawn(move || run(&client_id, &worker))?;
        Ok(Self {
            shared,
            thread: Some(thread),
        })
    }

    /// Entrega o estado atual do player (`None` limpa o status).
    /// Nunca bloqueia esperando o Discord: só troca o valor pendente.
    pub fn update(&self, now: Option<NowPlaying>) {
        if let Ok(mut slot) = self.shared.slot.lock() {
            slot.pending = Some(now);
            self.shared.wake.notify_one();
        }
    }

    /// Quantos amigos estão na sala com você (0 = fora de sala).
    pub fn set_friends(&self, friends: usize) {
        if let Ok(mut slot) = self.shared.slot.lock() {
            slot.friends = Some(friends);
            self.shared.wake.notify_one();
        }
    }
}

impl Drop for Discord {
    fn drop(&mut self) {
        if let Ok(mut slot) = self.shared.slot.lock() {
            slot.shutdown = true;
            self.shared.wake.notify_one();
        }
        if let Some(t) = self.thread.take() {
            if t.join().is_err() {
                eprintln!("[discord] a thread do Discord terminou com pânico");
            }
        }
    }
}

fn run(client_id: &str, shared: &Shared) {
    let mut client = DiscordIpcClient::new(client_id);
    let mut connected = false;
    let mut next_retry = Instant::now();
    let mut current: Option<NowPlaying> = None;
    let mut friends = 0;
    let mut sent: Option<Desired> = None;

    loop {
        // Espera uma atualização, o pedido de encerrar ou o tempo de tentar de novo.
        {
            let Ok(mut slot) = shared.slot.lock() else { return };
            if slot.pending.is_none() && slot.friends.is_none() && !slot.shutdown {
                slot = match shared.wake.wait_timeout(slot, RETRY_EVERY) {
                    Ok((s, _)) => s,
                    Err(_) => return,
                };
            }
            if slot.shutdown {
                break;
            }
            if let Some(p) = slot.pending.take() {
                current = p;
            }
            if let Some(f) = slot.friends.take() {
                friends = f;
            }
        }

        if !connected {
            if Instant::now() < next_retry {
                continue;
            }
            match client.connect() {
                Ok(()) => {
                    println!("[discord] conectado");
                    connected = true;
                    sent = None;
                }
                Err(_) => {
                    // Discord fechado: tenta de novo mais tarde, sem poluir o log.
                    next_retry = Instant::now() + RETRY_EVERY;
                    continue;
                }
            }
        }

        let want = desired(current.as_ref(), friends, unix_ms());
        if !needs_update(sent.as_ref(), &want) {
            continue;
        }
        match apply(&mut client, &want) {
            Ok(()) => sent = Some(want),
            Err(e) => {
                eprintln!("[discord] conexão perdida: {e}");
                let _ = client.close();
                connected = false;
                next_retry = Instant::now() + RETRY_EVERY;
            }
        }
    }

    if connected {
        let _ = apply(&mut client, &Desired::Clear);
        let _ = client.close();
    }
}

fn apply(client: &mut DiscordIpcClient, want: &Desired) -> Result<(), discord_rich_presence::error::Error> {
    match want {
        Desired::Clear => client.clear_activity()?,
        Desired::Show(s) => client.set_activity(build_activity(s))?,
    }
    // O Discord responde a cada comando. Ler a resposta esvazia a conexão
    // (senão as respostas se acumulam) e mostra erros de validação.
    let (_, reply) = client.recv()?;
    if reply.get("evt").and_then(|v| v.as_str()) == Some("ERROR") {
        let msg = reply
            .pointer("/data/message")
            .and_then(|v| v.as_str())
            .unwrap_or("erro desconhecido");
        eprintln!("[discord] o Discord recusou o status: {msg}");
    }
    Ok(())
}

fn build_activity(s: &Shown) -> Activity<'_> {
    let mut assets = Assets::new().large_text(s.title.as_str());
    if let Some(url) = &s.image_url {
        assets = assets.large_image(url.as_str());
    }
    let state = if s.playing {
        s.artist.clone()
    } else {
        fit(&format!("⏸ Pausado · {}", s.artist))
    };

    let mut activity = Activity::new()
        .activity_type(ActivityType::Listening)
        .status_display_type(StatusDisplayType::Details)
        .details(s.title.as_str())
        .state(state)
        .assets(assets);

    if let Some(start) = s.start_ms {
        let mut ts = Timestamps::new().start(start);
        if let Some(end) = s.end_ms {
            ts = ts.end(end);
        }
        activity = activity.timestamps(ts);
    }
    if let Some(id) = &s.video_id {
        activity = activity.buttons(vec![Button::new(
            "Ouvir no YouTube Music",
            format!("https://music.youtube.com/watch?v={id}"),
        )]);
    }
    activity
}

#[cfg(test)]
mod tests {
    use super::*;

    fn np(playing: bool, position_ms: u64) -> NowPlaying {
        NowPlaying {
            video_id: Some("dQw4w9WgXcQ".into()),
            is_ad: false,
            title: "Never Gonna Give You Up".into(),
            artist: "Rick Astley".into(),
            album: String::new(),
            artwork_url: Some("https://lh3.googleusercontent.com/capa".into()),
            playing,
            position_ms,
            duration_ms: 213_000,
            list_id: None,
        }
    }

    fn shown(d: &Desired) -> &Shown {
        match d {
            Desired::Show(s) => s,
            Desired::Clear => panic!("esperava Show"),
        }
    }

    #[test]
    fn playing_track_has_progress_bar() {
        let d = desired(Some(&np(true, 10_000)), 0, 1_000_000);
        let s = shown(&d);
        assert_eq!(s.start_ms, Some(990_000));
        assert_eq!(s.end_ms, Some(990_000 + 213_000));
    }

    #[test]
    fn paused_track_has_no_progress_bar() {
        let d = desired(Some(&np(false, 10_000)), 0, 1_000_000);
        assert_eq!(shown(&d).start_ms, None);
    }

    #[test]
    fn ads_and_nothing_clear_the_status() {
        let mut ad = np(true, 0);
        ad.is_ad = true;
        assert_eq!(desired(Some(&ad), 0, 0), Desired::Clear);
        assert_eq!(desired(None, 0, 0), Desired::Clear);
    }

    #[test]
    fn normal_progress_does_not_resend() {
        // 5 s depois, a posição avançou 5 s: o início calculado é o mesmo.
        let a = desired(Some(&np(true, 10_000)), 0, 1_000_000);
        let b = desired(Some(&np(true, 15_000)), 0, 1_005_000);
        assert!(!needs_update(Some(&a), &b));
    }

    #[test]
    fn seek_pause_and_track_change_resend() {
        let a = desired(Some(&np(true, 10_000)), 0, 1_000_000);
        let seek = desired(Some(&np(true, 60_000)), 0, 1_005_000);
        let paused = desired(Some(&np(false, 15_000)), 0, 1_005_000);
        let mut other = np(true, 0);
        other.title = "Outra".into();
        let other = desired(Some(&other), 0, 1_005_000);
        assert!(needs_update(Some(&a), &seek));
        assert!(needs_update(Some(&a), &paused));
        assert!(needs_update(Some(&a), &other));
        assert!(needs_update(None, &a));
        assert!(needs_update(Some(&a), &Desired::Clear));
        assert!(!needs_update(Some(&Desired::Clear), &Desired::Clear));
    }

    #[test]
    fn room_shows_friend_count() {
        let p = np(true, 0);
        assert_eq!(shown(&desired(Some(&p), 0, 0)).artist, "Rick Astley");
        assert_eq!(shown(&desired(Some(&p), 1, 0)).artist, "Rick Astley · com 1 amigo");
        assert_eq!(shown(&desired(Some(&p), 3, 0)).artist, "Rick Astley · com 3 amigos");
    }

    #[test]
    fn texts_fit_discord_limits() {
        assert_eq!(fit("a").chars().count(), 2);
        let long = fit(&"x".repeat(500));
        assert_eq!(long.chars().count(), MAX_TEXT);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn rejects_non_https_or_long_image() {
        let mut p = np(true, 0);
        p.artwork_url = Some("http://inseguro/capa".into());
        assert_eq!(shown(&desired(Some(&p), 0, 0)).image_url, None);
        p.artwork_url = Some(format!("https://{}", "a".repeat(300)));
        assert_eq!(shown(&desired(Some(&p), 0, 0)).image_url, None);
    }

    #[test]
    fn drop_stops_worker_without_discord() {
        // Sem Discord aberto (ou com ID falso), a thread precisa encerrar ao descartar.
        let d = Discord::start("0".into()).unwrap();
        d.update(Some(np(true, 0)));
        let started = Instant::now();
        drop(d);
        assert!(started.elapsed() < Duration::from_secs(5));
    }
}
