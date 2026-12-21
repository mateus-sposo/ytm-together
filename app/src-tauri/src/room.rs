//! Cliente da sala "Ouvir Juntos": conexão WebSocket com o servidor de salas.
//!
//! - O **host** envia o estado do próprio player (`SetPlayback`) quando muda a
//!   faixa, o play/pause ou quando há um salto na posição.
//! - Os **membros** recebem esse estado (`PlaybackChanged`) e o repassam à
//!   página como um "alvo" que o `bridge.js` persegue (troca de faixa, seek,
//!   play/pause).

use std::time::{SystemTime, UNIX_EPOCH};

use futures_util::{SinkExt, StreamExt};
use protocol::{
    decode, encode, ClientMessage, ClockSync, Member, MemberId, Playback, ServerMessage, Track,
    MAX_MESSAGE_BYTES,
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
/// Salto de posição (ms) que o host considera um seek e reenvia.
const HOST_SEEK_TOLERANCE_MS: i64 = 2_000;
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
    pub error: Option<String>,
}

impl RoomView {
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
}

impl Target {
    pub fn from_playback(p: &Playback, clock: &ClockSync) -> Self {
        let t = p.track.as_ref();
        Self {
            video_id: t.map(|t| t.video_id.clone()),
            title: t.map(|t| t.title.clone()).unwrap_or_default(),
            artist: t.map(|t| t.artist.clone()).unwrap_or_default(),
            duration_ms: t.map_or(0, |t| t.duration_ms),
            playing: p.playing,
            position_ms: p.position_ms,
            at_local_ms: clock.to_local(p.at),
        }
    }
}

/// Último estado que o host enviou, para decidir se vale reenviar.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sent {
    video_id: Option<String>,
    playing: bool,
    /// Instante local em que a faixa "começou" (agora - posição).
    start_ms: i64,
}

/// Decide se o host deve enviar o estado do player à sala.
pub fn host_should_send(last: Option<&Sent>, np: &NowPlaying, now_ms: i64) -> Option<Sent> {
    if np.is_ad {
        // Durante o anúncio do host, os outros continuam na última faixa.
        return None;
    }
    let next = Sent {
        video_id: np.video_id.clone(),
        playing: np.playing,
        start_ms: now_ms - np.position_ms as i64,
    };
    let changed = match last {
        None => true,
        Some(l) => {
            l.video_id != next.video_id
                || l.playing != next.playing
                || (l.start_ms - next.start_ms).abs() > HOST_SEEK_TOLERANCE_MS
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
        } => {
            println!("[sala] na sala {code} com {} membro(s)", members.len());
            room.view.is_host = members.iter().any(|m| m.id == you && m.is_host);
            room.view.code = Some(code);
            room.view.you = Some(you);
            room.view.members = members;
            room.view.error = None;
            room.last_sent = None;
            room.target = (!room.view.is_host).then(|| Target::from_playback(&playback, &room.clock));
            target_changed = true;
        }
        ServerMessage::MembersChanged { members } => {
            let was_host = room.view.is_host;
            let you = room.view.you;
            room.view.is_host = members.iter().any(|m| Some(m.id) == you && m.is_host);
            room.view.members = members;
            if room.view.is_host && !was_host {
                // Virou host: para de seguir e passa a enviar o próprio player.
                println!("[sala] agora você é o host");
                room.target = None;
                room.last_sent = None;
                target_changed = true;
            }
        }
        ServerMessage::PlaybackChanged { playback } => {
            if !room.view.is_host {
                room.target = Some(Target::from_playback(&playback, &room.clock));
                target_changed = true;
            }
        }
        ServerMessage::RoomLeft => {
            println!("[sala] você saiu da sala");
            return false;
        }
        ServerMessage::Chat { name, text, .. } => {
            println!("[sala] {name}: {text}");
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
        }
    }

    #[test]
    fn host_sends_first_state_and_changes_only() {
        let first = host_should_send(None, &np("aaa", true, 0), 10_000).expect("primeiro envio");
        // 5 s depois, tocando normalmente: nada a enviar.
        assert!(host_should_send(Some(&first), &np("aaa", true, 5_000), 15_000).is_none());
        // Pausou, trocou de faixa ou pulou: envia.
        assert!(host_should_send(Some(&first), &np("aaa", false, 5_000), 15_000).is_some());
        assert!(host_should_send(Some(&first), &np("bbb", true, 0), 15_000).is_some());
        assert!(host_should_send(Some(&first), &np("aaa", true, 60_000), 15_000).is_some());
    }

    #[test]
    fn host_ads_are_not_sent() {
        let mut ad = np("aaa", true, 0);
        ad.is_ad = true;
        assert!(host_should_send(None, &ad, 0).is_none());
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
            }),
            playing: true,
            position_ms: 30_000,
            at: 10_500,
        };
        let t = Target::from_playback(&p, &clock);
        assert_eq!(t.at_local_ms, 10_000);
        assert_eq!(t.video_id.as_deref(), Some("aaa"));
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
