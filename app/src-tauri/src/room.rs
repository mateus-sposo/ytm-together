//! Cliente da sala "Ouvir Juntos": conexão WebSocket com o servidor de salas.
//!
//! - Quem **pode controlar** (o host, ou todos no modo `Everyone`) envia o
//!   estado do próprio player (`SetPlayback`) quando muda a faixa, o
//!   play/pause ou quando há um salto na posição.
//! - **Todos** recebem o estado da sala (`PlaybackChanged`) e o repassam à
//!   página como um "alvo" que o `bridge.js` persegue (troca de faixa, seek,
//!   play/pause).
//!
//! Para não haver eco (A envia, B recebe, B reenvia...), o estado recebido é
//! marcado como "já enviado", e enquanto o player ainda está indo para a faixa
//! do alvo nada é enviado.

use std::collections::VecDeque;
use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use protocol::{
    decode, encode, ClientMessage, ClockSync, ControlMode, Member, MemberId, Playback, QueueItem,
    ServerMessage, Track, MAX_MESSAGE_BYTES,
};
use serde::Serialize;
use tauri::{AppHandle, Manager};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::Message;

use crate::player::NowPlaying;
use crate::AppState;

/// Mensagens esperando envio. O player manda no máximo uma por segundo; se a
/// fila encher, a conexão está travada e a mensagem é descartada com aviso.
const OUT_QUEUE: usize = 32;
/// Mensagens do chat guardadas para mostrar depois que a página recarrega.
const CHAT_HISTORY: usize = 50;
/// Salto de posição (ms) considerado um seek, que é reenviado.
const SEEK_TOLERANCE_MS: i64 = 2_000;
/// Tempo para o player chegar à faixa do alvo (recarregar a página, anúncio curto).
const CONVERGE_MS: i64 = 15_000;
/// Perto do fim da faixa, uma troca é o "a seguir" automático do YouTube Music.
const AUTOPLAY_WINDOW_MS: u64 = 3_000;
/// Pelo relógio, quanto antes do fim a faixa da sala já conta como terminando
/// (as janelas podem estar alguns segundos adiantadas umas das outras).
const END_WINDOW_MS: u64 = 5_000;
const PING_EVERY: std::time::Duration = std::time::Duration::from_secs(10);

pub fn unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

/// O que a página precisa saber da sala.
#[derive(Debug, Clone, Default, Serialize)]
pub struct RoomView {
    pub connected: bool,
    pub code: Option<String>,
    pub you: Option<MemberId>,
    pub members: Vec<Member>,
    pub is_host: bool,
    pub mode: ControlMode,
    /// Pode trocar, pausar e pular (host, ou todos no modo `Everyone`).
    pub can_control: bool,
    pub queue: Vec<QueueItem>,
    /// Quem votou para pular a música atual, e quantos votos são precisos.
    pub skip_votes: Vec<MemberId>,
    pub skip_needed: usize,
    /// Últimas mensagens do chat (a página recarrega a cada faixa, então o
    /// histórico fica aqui).
    pub chat: VecDeque<ChatLine>,
    /// Quantas mensagens chegaram desde que você entrou (para contar as não lidas).
    pub chat_total: u64,
    /// Se você hospeda a sala: os IPs deste PC para passar aos amigos.
    pub host_addresses: Vec<String>,
    pub error: Option<String>,
}

/// Uma mensagem do chat da sala.
#[derive(Debug, Clone, Serialize)]
pub struct ChatLine {
    pub from: MemberId,
    pub name: String,
    pub text: String,
}

impl RoomView {
    fn update_roles(&mut self) {
        self.is_host = self
            .members
            .iter()
            .any(|m| Some(m.id) == self.you && m.is_host);
        self.can_control = self.code.is_some() && (self.is_host || self.mode == ControlMode::Everyone);
    }

    /// Quantos amigos estão na sala com você.
    pub fn friends(&self) -> usize {
        if self.code.is_some() {
            self.members.len().saturating_sub(1)
        } else {
            0
        }
    }
}

/// Alvo de reprodução para um membro, já no relógio local.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Target {
    pub video_id: Option<String>,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
    pub playing: bool,
    pub position_ms: u64,
    pub at_local_ms: i64,
    /// Playlist/mix de quem escolheu a faixa, para abrir na mesma lista.
    pub list_id: Option<String>,
}

impl Target {
    pub fn from_playback(p: &Playback, clock: &ClockSync) -> Self {
        let t = p.track.as_ref();
        Self {
            video_id: t.map(|t| t.video_id.clone()),
            list_id: t.and_then(|t| t.list_id.clone()),
            title: t.map(|t| t.title.clone()).unwrap_or_default(),
            artist: t.map(|t| t.artist.clone()).unwrap_or_default(),
            duration_ms: t.map_or(0, |t| t.duration_ms),
            playing: p.playing,
            position_ms: p.position_ms,
            at_local_ms: clock.to_local(p.at),
        }
    }
}

impl Target {
    /// Posição esperada agora, no relógio local.
    pub fn expected_position(&self, now_ms: i64) -> u64 {
        if self.playing {
            self.position_ms + (now_ms - self.at_local_ms).max(0) as u64
        } else {
            self.position_ms
        }
    }

    /// A faixa está tocando e termina em menos de `window_ms` (ou já terminou).
    pub fn ending(&self, now_ms: i64, window_ms: u64) -> bool {
        self.playing
            && self.duration_ms > 0
            && self.expected_position(now_ms) + window_ms >= self.duration_ms
    }

    /// O player já chegou a este alvo (mesma faixa, play/pause e posição).
    pub fn reached_by(&self, np: &NowPlaying, now_ms: i64) -> bool {
        self.video_id == np.video_id
            && self.playing == np.playing
            && (np.position_ms as i64 - self.expected_position(now_ms) as i64).abs() <= SEEK_TOLERANCE_MS
    }

    pub fn from_now_playing(np: &NowPlaying, now_ms: i64) -> Self {
        Self {
            video_id: np.video_id.clone(),
            list_id: np.list_id.clone(),
            title: np.title.clone(),
            artist: np.artist.clone(),
            duration_ms: np.duration_ms,
            playing: np.playing,
            position_ms: np.position_ms,
            at_local_ms: now_ms,
        }
    }
}

/// Último estado da sala conhecido por este app (enviado ou recebido),
/// para decidir se vale enviar de novo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    video_id: Option<String>,
    playing: bool,
    /// Instante local em que a faixa "começou" (agora - posição). Só vale
    /// tocando: pausado, ele anda com o relógio.
    start_ms: i64,
    /// Posição; é o que se compara com a faixa pausada.
    position_ms: u64,
    duration_ms: u64,
}

impl Sent {
    pub fn from_target(t: &Target) -> Self {
        Self {
            video_id: t.video_id.clone(),
            playing: t.playing,
            start_ms: t.at_local_ms - t.position_ms as i64,
            position_ms: t.position_ms,
            duration_ms: t.duration_ms,
        }
    }
}

/// O que se sabe da sala na hora de decidir um envio.
pub struct SendContext<'a> {
    pub last: Option<&'a Sent>,
    pub target: Option<&'a Target>,
    /// Ainda chegando ao alvo que veio da sala (abrindo a faixa, buscando a
    /// posição): nada do player é escolha sua.
    pub converging: bool,
    pub queue_has_items: bool,
    /// Só o "a seguir" do host decide a próxima faixa: os mixes do YouTube Music
    /// são gerados por janela, então cada um teria uma próxima diferente.
    pub is_host: bool,
    /// Estado anterior do próprio player.
    pub previous: Option<&'a NowPlaying>,
}

/// Decide se quem pode controlar deve enviar o estado do player à sala.
pub fn should_send(ctx: &SendContext<'_>, np: &NowPlaying, now_ms: i64) -> Option<Sent> {
    if np.is_ad {
        // Durante um anúncio, os outros continuam na última faixa.
        return None;
    }
    if ctx.converging {
        // Ainda indo para o estado que chegou da sala (abrindo a faixa, buscando
        // a posição): não é uma escolha sua, e reenviar puxaria os outros de volta.
        return None;
    }
    let at_end = |p: &NowPlaying| p.duration_ms > 0 && p.position_ms + AUTOPLAY_WINDOW_MS >= p.duration_ms;
    if ctx.queue_has_items || !ctx.is_host {
        if let Some(t) = ctx.target {
            if t.video_id.is_some() && t.video_id != np.video_id && t.ending(now_ms, END_WINDOW_MS) {
                // Pelo relógio da sala a faixa acabou. O player só informa a
                // posição de tempos em tempos, então o estado anterior pode
                // estar atrasado e não mostrar o fim.
                return None;
            }
        }
        if let Some(prev) = ctx.previous {
            if at_end(prev) && prev.video_id != np.video_id {
                // O YouTube Music pulou sozinho no fim da faixa; quem escolhe é
                // a fila ou, sem fila, o "a seguir" do host.
                return None;
            }
        }
    }
    if !ctx.is_host && !np.playing && at_end(np) {
        // Parado no fim da faixa esperando a próxima da sala: não é uma pausa.
        return None;
    }
    let next = Sent {
        video_id: np.video_id.clone(),
        playing: np.playing,
        start_ms: now_ms - np.position_ms as i64,
        position_ms: np.position_ms,
        duration_ms: np.duration_ms,
    };
    let changed = match ctx.last {
        None => true,
        Some(l) => {
            l.video_id != next.video_id
                || l.playing != next.playing
                // Tocando, um salto muda o início; pausado, muda a posição.
                || (next.playing && (l.start_ms - next.start_ms).abs() > SEEK_TOLERANCE_MS)
                || (!next.playing && (l.position_ms as i64 - next.position_ms as i64).abs() > SEEK_TOLERANCE_MS)
                // Faixa vinda da fila chega sem duração: quem toca informa.
                || (l.duration_ms == 0 && next.duration_ms > 0)
        }
    };
    changed.then_some(next)
}

pub fn set_playback_message(np: &NowPlaying) -> ClientMessage {
    ClientMessage::SetPlayback {
        track: np.video_id.as_ref().map(|id| Track {
            video_id: id.clone(),
            title: np.title.clone(),
            artist: np.artist.clone(),
            duration_ms: np.duration_ms,
            list_id: np.list_id.clone(),
        }),
        playing: np.playing,
        position_ms: np.position_ms,
    }
}

/// Estado da sala guardado no app.
#[derive(Default)]
pub struct RoomState {
    pub view: RoomView,
    pub target: Option<Target>,
    pub target_set_at: i64,
    /// O player já chegou ao alvo atual (ou o alvo é o seu próprio estado).
    pub target_reached: bool,
    pub clock: ClockSync,
    pub last_sent: Option<Sent>,
    sender: Option<mpsc::Sender<ClientMessage>>,
    task: Option<tauri::async_runtime::JoinHandle<()>>,
    /// Aumenta a cada nova conexão; mensagens de conexões antigas são ignoradas.
    generation: u64,
}

impl RoomState {
    /// Envia sem esperar. Falha se não houver conexão ou se a fila estiver cheia.
    pub fn send(&self, msg: ClientMessage) -> Result<(), String> {
        let tx = self.sender.as_ref().ok_or("sem conexão com o servidor")?;
        tx.try_send(msg).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => "conexão travada, tente de novo".to_owned(),
            mpsc::error::TrySendError::Closed(_) => "conexão encerrada".to_owned(),
        })
    }

    /// Guarda o estado da sala como alvo (e como "já enviado", para não ecoar).
    fn set_target(&mut self, target: Target) {
        self.last_sent = Some(Sent::from_target(&target));
        self.target = Some(target);
        self.target_set_at = unix_ms();
        self.target_reached = false;
    }

    /// Envia o estado do player se você pode controlar e algo mudou.
    /// Devolve o novo alvo para a página, se houve envio.
    pub fn share(&mut self, previous: Option<&NowPlaying>, np: &NowPlaying) -> Option<Target> {
        if !self.view.can_control {
            return None;
        }
        let now = unix_ms();
        if !self.target_reached {
            let reached = self.target.as_ref().map_or(true, |t| t.video_id.is_none() || t.reached_by(np, now));
            // Se não chegar em tempo (faixa indisponível, anúncio longo), a
            // pessoa volta a ter o controle do próprio player.
            if reached || now - self.target_set_at >= CONVERGE_MS {
                self.target_reached = true;
            }
        }
        let ctx = SendContext {
            last: self.last_sent.as_ref(),
            target: self.target.as_ref(),
            converging: !self.target_reached,
            queue_has_items: !self.view.queue.is_empty(),
            is_host: self.view.is_host,
            previous,
        };
        let sent = should_send(&ctx, np, now)?;
        if let Err(e) = self.send(set_playback_message(np)) {
            eprintln!("[sala] não consegui enviar o player: {e}");
            return None;
        }
        // Seu próprio estado passa a ser o alvo, para o bridge.js não desfazê-lo.
        let target = Target::from_now_playing(np, now);
        self.target = Some(target.clone());
        self.target_set_at = now;
        self.target_reached = true;
        self.last_sent = Some(sent);
        Some(target)
    }

    /// Encerra a conexão atual (se houver) e limpa a sala.
    pub fn disconnect(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.sender = None;
        self.generation += 1;
        self.view = RoomView::default();
        self.target = None;
        self.last_sent = None;
        self.clock = ClockSync::default();
    }
}

/// Conecta ao servidor e envia a primeira mensagem (criar ou entrar na sala).
pub async fn connect(app: AppHandle, url: String, first: ClientMessage) -> Result<(), String> {
    let url = url.trim().to_owned();
    if !(url.starts_with("ws://") || url.starts_with("wss://")) || url.len() > 200 {
        return Err("o endereço do servidor deve começar com ws://".into());
    }

    // Fecha a conexão anterior antes de abrir outra.
    let generation = {
        let state = app.state::<AppState>();
        let mut room = state.room.lock().map_err(|_| "estado corrompido")?;
        room.disconnect();
        room.generation
    };
    push_view(&app);

    let config = WebSocketConfig::default()
        .max_message_size(Some(MAX_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_MESSAGE_BYTES));
    let connecting = tokio_tungstenite::connect_async_with_config(url.as_str(), Some(config), true);
    let (socket, _) = tokio::time::timeout(std::time::Duration::from_secs(8), connecting)
        .await
        .map_err(|_| "o servidor não respondeu (verifique o endereço)".to_owned())?
        .map_err(|e| format!("não consegui conectar: {e}"))?;

    let (tx, rx) = mpsc::channel(OUT_QUEUE);
    tx.try_send(first).map_err(|_| "fila de envio cheia")?;
    {
        let state = app.state::<AppState>();
        let mut room = state.room.lock().map_err(|_| "estado corrompido")?;
        if room.generation != generation {
            return Err("outra conexão foi aberta no meio do caminho".into());
        }
        room.sender = Some(tx);
        room.view.connected = true;
        let task_app = app.clone();
        room.task = Some(tauri::async_runtime::spawn(run(task_app, socket, rx, generation)));
    }
    println!("[sala] conectado a {url}");
    Ok(())
}

type Socket = tokio_tungstenite::WebSocketStream<
    tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
>;

async fn run(app: AppHandle, socket: Socket, mut rx: mpsc::Receiver<ClientMessage>, generation: u64) {
    let (mut sink, mut stream) = socket.split();
    let mut ping = tokio::time::interval(PING_EVERY);
    let mut reason = "conexão com o servidor perdida".to_owned();

    loop {
        tokio::select! {
            out = rx.recv() => {
                let Some(msg) = out else { break };
                if sink.send(Message::Text(encode(&msg).into())).await.is_err() {
                    break;
                }
            }
            _ = ping.tick() => {
                let msg = ClientMessage::Ping { client_sent: unix_ms() };
                if sink.send(Message::Text(encode(&msg).into())).await.is_err() {
                    break;
                }
            }
            frame = stream.next() => {
                match frame {
                    Some(Ok(Message::Text(text))) => match decode::<ServerMessage>(text.as_bytes()) {
                        Ok(msg) => {
                            if !handle(&app, generation, msg) {
                                reason.clear();
                                break;
                            }
                        }
                        Err(e) => eprintln!("[sala] mensagem inválida do servidor: {e}"),
                    },
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Ok(_)) => {}
                    Some(Err(e)) => {
                        reason = format!("conexão perdida: {e}");
                        break;
                    }
                }
            }
        }
    }
    let _ = sink.close().await;

    // Só limpa se esta ainda for a conexão atual.
    let state = app.state::<AppState>();
    if let Ok(mut room) = state.room.lock() {
        if room.generation == generation {
            room.disconnect();
            if !reason.is_empty() {
                room.view.error = Some(reason);
            }
        } else {
            return;
        }
    }
    println!("[sala] desconectado");
    push_view(&app);
    push_target(&app, None);
}

/// Aplica uma mensagem do servidor. Devolve `false` para encerrar a conexão.
fn handle(app: &AppHandle, generation: u64, msg: ServerMessage) -> bool {
    let state = app.state::<AppState>();
    let Ok(mut room) = state.room.lock() else { return false };
    if room.generation != generation {
        return false;
    }
    let mut target_changed = false;
    match msg {
        ServerMessage::Pong {
            client_sent,
            server_time,
        } => {
            room.clock.add_sample(client_sent, server_time, unix_ms());
            return true;
        }
        ServerMessage::RoomJoined {
            code,
            you,
            members,
            playback,
            mode,
            queue,
        } => {
            println!("[sala] na sala {code} com {} membro(s)", members.len());
            room.view.code = Some(code);
            room.view.you = Some(you);
            room.view.members = members;
            room.view.mode = mode;
            room.view.queue = queue;
            room.view.skip_votes.clear();
            room.view.chat.clear();
            room.view.chat_total = 0;
            room.view.error = None;
            room.view.update_roles();
            if playback.track.is_some() {
                let target = Target::from_playback(&playback, &room.clock);
                room.set_target(target);
            } else {
                // Sala sem música ainda: quem controla começa enviando a sua.
                room.target = None;
                room.last_sent = None;
            }
            target_changed = true;
        }
        ServerMessage::MembersChanged { members } => {
            let was_host = room.view.is_host;
            room.view.members = members;
            room.view.update_roles();
            if room.view.is_host && !was_host {
                println!("[sala] agora você é o host");
            }
        }
        ServerMessage::ModeChanged { mode } => {
            println!(
                "[sala] {}",
                match mode {
                    ControlMode::Host => "agora só o host controla",
                    ControlMode::Everyone => "agora todos controlam",
                }
            );
            room.view.mode = mode;
            room.view.update_roles();
        }
        ServerMessage::QueueChanged { queue } => {
            room.view.queue = queue;
        }
        ServerMessage::PlaybackChanged { playback, by } => {
            if let Some(t) = &playback.track {
                let who = match by {
                    None => "fila".to_owned(),
                    Some(id) => room
                        .view
                        .members
                        .iter()
                        .find(|m| m.id == id)
                        .map_or_else(|| format!("membro {id}"), |m| m.name.clone()),
                };
                println!(
                    "[sala] {} {} ({who})",
                    if playback.playing { "▶" } else { "⏸" },
                    t.title
                );
            }
            let target = Target::from_playback(&playback, &room.clock);
            room.set_target(target);
            target_changed = true;
        }
        ServerMessage::RoomLeft => {
            println!("[sala] você saiu da sala");
            return false;
        }
        ServerMessage::Chat { from, name, text } => {
            println!("[sala] {name}: {text}");
            if room.view.chat.len() >= CHAT_HISTORY {
                room.view.chat.pop_front();
            }
            room.view.chat.push_back(ChatLine { from, name, text });
            room.view.chat_total += 1;
        }
        ServerMessage::SkipVotes { votes, needed } => {
            room.view.skip_votes = votes;
            room.view.skip_needed = needed;
        }
        ServerMessage::SkipRequested => {
            println!("[sala] a sala votou para pular");
            drop(room);
            eval_in_page(app, "window.__ytmTogether && window.__ytmTogether.onSkip()".into());
            return true;
        }
        ServerMessage::Error { message } => {
            eprintln!("[sala] erro do servidor: {message}");
            room.view.error = Some(message);
        }
    }
    let target = room.target.clone();
    let friends = room.view.friends();
    drop(room);

    if let Ok(discord) = state.discord.lock() {
        if let Some(d) = discord.as_ref() {
            d.set_friends(friends);
        }
    }
    push_view(app);
    if target_changed {
        push_target(app, target.as_ref());
    }
    true
}

fn eval_in_page(app: &AppHandle, js: String) {
    if let Some(window) = app.get_webview_window("main") {
        if let Err(e) = window.eval(js) {
            eprintln!("[sala] não consegui atualizar a página: {e}");
        }
    }
}

/// Manda o estado da sala ao painel da página.
pub fn push_view(app: &AppHandle) {
    let state = app.state::<AppState>();
    let Ok(room) = state.room.lock() else { return };
    let json = serde_json::to_string(&room.view).unwrap_or_else(|_| "null".into());
    drop(room);
    eval_in_page(app, format!("window.__ytmTogether && window.__ytmTogether.onRoom({json})"));
}

/// Manda o alvo de reprodução (ou `null`) ao `bridge.js`.
pub fn push_target(app: &AppHandle, target: Option<&Target>) {
    let json = serde_json::to_string(&target).unwrap_or_else(|_| "null".into());
    eval_in_page(app, format!("window.__ytmTogether && window.__ytmTogether.onTarget({json})"));
}

#[cfg(test)]
mod tests {
    use super::*;

    fn np(id: &str, playing: bool, position_ms: u64) -> NowPlaying {
        NowPlaying {
            video_id: Some(id.into()),
            is_ad: false,
            title: "Faixa".into(),
            artist: "Artista".into(),
            album: String::new(),
            artwork_url: None,
            playing,
            position_ms,
            duration_ms: 200_000,
            list_id: None,
        }
    }

    fn ctx<'a>(last: Option<&'a Sent>) -> SendContext<'a> {
        SendContext {
            last,
            target: None,
            converging: false,
            queue_has_items: false,
            is_host: true,
            previous: None,
        }
    }

    fn target(id: &str, playing: bool, position_ms: u64, at: i64, duration_ms: u64) -> Target {
        Target {
            video_id: Some(id.into()),
            title: "Faixa".into(),
            artist: "Artista".into(),
            duration_ms,
            playing,
            position_ms,
            at_local_ms: at,
            list_id: None,
        }
    }

    #[test]
    fn sends_first_state_and_changes_only() {
        let first = should_send(&ctx(None), &np("aaa", true, 0), 10_000).expect("primeiro envio");
        let c = ctx(Some(&first));
        // 5 s depois, tocando normalmente: nada a enviar.
        assert!(should_send(&c, &np("aaa", true, 5_000), 15_000).is_none());
        // Pausou, trocou de faixa ou pulou: envia.
        assert!(should_send(&c, &np("aaa", false, 5_000), 15_000).is_some());
        assert!(should_send(&c, &np("bbb", true, 0), 15_000).is_some());
        assert!(should_send(&c, &np("aaa", true, 60_000), 15_000).is_some());
    }

    #[test]
    fn paused_state_is_not_resent_as_time_passes() {
        // Pausado em 31 s: a posição não anda, mas o relógio sim.
        let paused = should_send(&ctx(None), &np("aaa", false, 31_000), 10_000).unwrap();
        let c = ctx(Some(&paused));
        assert!(should_send(&c, &np("aaa", false, 31_000), 60_000).is_none());
        // O mesmo vale para um estado pausado recebido da sala.
        let t = target("aaa", false, 31_000, 10_000, 200_000);
        let received = Sent::from_target(&t);
        let c = ctx(Some(&received));
        assert!(should_send(&c, &np("aaa", false, 31_000), 60_000).is_none());
        // Mover a barra com a música pausada é um seek: envia.
        assert!(should_send(&c, &np("aaa", false, 90_000), 60_000).is_some());
    }

    #[test]
    fn ads_are_not_sent() {
        let mut ad = np("aaa", true, 0);
        ad.is_ad = true;
        assert!(should_send(&ctx(None), &ad, 0).is_none());
    }

    #[test]
    fn received_state_is_not_echoed() {
        // Chegou "bbb" tocando de 10 s, no instante 1_000.
        let t = target("bbb", true, 10_000, 1_000, 200_000);
        let last = Sent::from_target(&t);
        let mut c = SendContext {
            last: Some(&last),
            target: Some(&t),
            converging: true,
            queue_has_items: false,
            is_host: true,
            previous: None,
        };
        // Ainda na faixa antiga, recarregando: não envia a antiga de volta.
        assert!(should_send(&c, &np("aaa", true, 50_000), 3_000).is_none());
        // Abriu a faixa certa, mas ainda no começo (antes do seek): não puxa os
        // outros de volta para o 0:00.
        assert!(should_send(&c, &np("bbb", true, 0), 3_000).is_none());

        // Só conta como "chegou" com a faixa, o play/pause e a posição certos.
        assert!(!t.reached_by(&np("bbb", true, 0), 3_000));
        assert!(!t.reached_by(&np("bbb", false, 12_000), 3_000));
        assert!(t.reached_by(&np("bbb", true, 12_500), 3_000));

        // Depois de chegar, nada a enviar; uma escolha sua vale.
        c.converging = false;
        assert!(should_send(&c, &np("bbb", true, 12_000), 3_000).is_none());
        assert!(should_send(&c, &np("bbb", false, 12_000), 3_000).is_some());
    }

    #[test]
    fn room_clock_detects_end_even_with_stale_report() {
        // A sala toca "aaa" (200 s) desde o instante 0.
        let t = target("aaa", true, 0, 0, 200_000);
        let last = Sent::from_target(&t);
        // O último estado informado pelo player é de 8 s antes do fim.
        let stale = np("aaa", true, 190_000);
        let c = SendContext {
            last: Some(&last),
            target: Some(&t),
            converging: false,
            queue_has_items: false,
            is_host: false,
            previous: Some(&stale),
        };
        // O mix de quem não é host pulou no fim: não envia.
        assert!(should_send(&c, &np("zzz", true, 0), 198_000).is_none());
        // Trocar de música no meio da faixa continua valendo.
        assert!(should_send(&c, &np("zzz", true, 0), 100_000).is_some());
    }

    #[test]
    fn autoplay_at_end_yields_to_queue() {
        let first = should_send(&ctx(None), &np("aaa", true, 0), 0).unwrap();
        let ending = np("aaa", true, 199_000); // a faixa tem 200 s
        let mut c = ctx(Some(&first));
        c.previous = Some(&ending);
        c.queue_has_items = true;
        assert!(should_send(&c, &np("zzz", true, 0), 200_000).is_none());
        // Sem fila, o "a seguir" do YouTube Music vale.
        c.queue_has_items = false;
        assert!(should_send(&c, &np("zzz", true, 0), 200_000).is_some());
    }

    #[test]
    fn only_host_autoplay_picks_next_track() {
        let first = should_send(&ctx(None), &np("aaa", true, 0), 0).unwrap();
        let ending = np("aaa", true, 199_000); // a faixa tem 200 s
        let mut c = ctx(Some(&first));
        c.previous = Some(&ending);
        c.is_host = false;
        // O mix de quem não é host pulou para outra faixa: não envia.
        assert!(should_send(&c, &np("zzz", true, 0), 200_000).is_none());
        // Parado no fim esperando a próxima da sala: não é uma pausa.
        assert!(should_send(&c, &np("aaa", false, 199_500), 200_000).is_none());
        // Pausar no meio da faixa continua valendo.
        c.previous = None;
        assert!(should_send(&c, &np("aaa", false, 50_000), 60_000).is_some());
    }

    #[test]
    fn queued_track_duration_is_reported() {
        // Faixa vinda da fila: sem duração conhecida.
        let t = target("qqq", true, 0, 1_000, 0);
        let last = Sent::from_target(&t);
        let c = SendContext {
            last: Some(&last),
            target: Some(&t),
            converging: false,
            queue_has_items: false,
            is_host: true,
            previous: None,
        };
        assert!(should_send(&c, &np("qqq", true, 2_000), 3_000).is_some());
    }

    #[test]
    fn target_uses_local_clock() {
        let mut clock = ClockSync::default();
        clock.add_sample(1_000, 1_550, 1_100); // servidor 500 ms à frente
        let p = Playback {
            track: Some(Track {
                video_id: "aaa".into(),
                title: "Faixa".into(),
                artist: "Artista".into(),
                duration_ms: 200_000,
                list_id: Some("PLabc".into()),
            }),
            playing: true,
            position_ms: 30_000,
            at: 10_500,
        };
        let t = Target::from_playback(&p, &clock);
        assert_eq!(t.at_local_ms, 10_000);
        assert_eq!(t.video_id.as_deref(), Some("aaa"));
        assert_eq!(t.list_id.as_deref(), Some("PLabc"));
    }

    #[test]
    fn friends_count_excludes_you() {
        let mut v = RoomView::default();
        assert_eq!(v.friends(), 0);
        v.code = Some("ABCDEF".into());
        v.members = (1..=4)
            .map(|id| Member {
                id,
                name: "M".into(),
                is_host: id == 1,
            })
            .collect();
        assert_eq!(v.friends(), 3);
    }
}
