//! Servidor de salas do YTM Together.
//!
//! Roda sozinho (`cargo run -p server`) ou embutido no app: quem cria a sala
//! sobe o servidor no próprio PC. Os amigos conectam em `ws://<ip-do-host>:7878/ws`.

mod rooms;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use axum::routing::get;
use axum::Router;
use futures_util::{SinkExt, StreamExt};
use protocol::{
    decode, encode, ClientMessage, MemberId, ServerMessage, MAX_MESSAGE_BYTES, ROOM_CODE_ALPHABET,
    ROOM_CODE_LEN,
};
use tokio::sync::mpsc;

use rooms::{Outbox, Rooms};

/// Porta padrão das salas.
pub const DEFAULT_PORT: u16 = 7878;
/// Mensagens pendentes por cliente. Um cliente que não acompanha é desconectado,
/// em vez de fazer a memória do servidor crescer.
const OUT_QUEUE: usize = 64;

#[derive(Clone, Default)]
struct Server {
    rooms: Arc<Mutex<Rooms>>,
    clients: Arc<Mutex<HashMap<MemberId, mpsc::Sender<ServerMessage>>>>,
    next_id: Arc<AtomicU64>,
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

fn random_code() -> String {
    (0..ROOM_CODE_LEN)
        .map(|_| ROOM_CODE_ALPHABET[rand::random_range(0..ROOM_CODE_ALPHABET.len())] as char)
        .collect()
}

impl Server {
    /// Entrega mensagens sem esperar: quem está com a fila cheia é desconectado.
    fn deliver(&self, out: Outbox) {
        let mut clients = self.clients.lock().expect("lock dos clientes");
        let mut slow = Vec::new();
        for (to, msg) in out {
            if let Some(tx) = clients.get(&to) {
                if let Err(mpsc::error::TrySendError::Full(_)) = tx.try_send(msg) {
                    slow.push(to);
                }
            }
        }
        for id in slow {
            // Sem o último `Sender`, a tarefa de escrita do cliente termina e a
            // conexão é encerrada e limpa normalmente.
            if clients.remove(&id).is_some() {
                eprintln!("[server] cliente {id} lento demais, desconectando");
            }
        }
    }

    fn dispatch(&self, from: MemberId, msg: ClientMessage) {
        let log = match &msg {
            ClientMessage::CreateRoom { .. } => Some("criou uma sala"),
            ClientMessage::JoinRoom { .. } => Some("entrou numa sala"),
            ClientMessage::LeaveRoom => Some("saiu da sala"),
            _ => None,
        };
        let out = {
            let mut rooms = self.rooms.lock().expect("lock das salas");
            let out = rooms.handle(from, msg, now_ms(), &mut random_code);
            if let Some(what) = log {
                println!("[server] cliente {from} {what} ({} salas)", rooms.room_count());
            }
            out
        };
        self.deliver(out);
    }
}

async fn ws_handler(ws: WebSocketUpgrade, State(server): State<Server>) -> Response {
    ws.max_message_size(MAX_MESSAGE_BYTES)
        .max_frame_size(MAX_MESSAGE_BYTES)
        .on_upgrade(move |socket| client(socket, server))
}

async fn client(socket: WebSocket, server: Server) {
    let id = server.next_id.fetch_add(1, Ordering::Relaxed) + 1;
    let (tx, mut rx) = mpsc::channel::<ServerMessage>(OUT_QUEUE);
    server.clients.lock().expect("lock dos clientes").insert(id, tx);
    println!("[server] cliente {id} conectado");

    let (mut sink, mut stream) = socket.split();

    let writer = async {
        while let Some(msg) = rx.recv().await {
            if sink.send(Message::Text(encode(&msg).into())).await.is_err() {
                break;
            }
        }
        let _ = sink.close().await;
    };

    let reader = async {
        while let Some(Ok(frame)) = stream.next().await {
            match frame {
                Message::Text(text) => match decode::<ClientMessage>(text.as_bytes()) {
                    Ok(msg) => server.dispatch(id, msg),
                    Err(e) => server.deliver(vec![(
                        id,
                        ServerMessage::Error {
                            message: e.to_string(),
                        },
                    )]),
                },
                Message::Close(_) => break,
                // Ping/Pong são respondidos pelo axum; binário não faz parte do protocolo.
                _ => {}
            }
        }
    };

    // Termina quando o cliente fecha a conexão ou quando a escrita para
    // (erro de rede ou cliente lento removido em `deliver`).
    tokio::select! {
        () = writer => {}
        () = reader => {}
    }

    server.clients.lock().expect("lock dos clientes").remove(&id);
    let out = server.rooms.lock().expect("lock das salas").disconnect(id);
    server.deliver(out);
    println!("[server] cliente {id} desconectado");
}

/// Cancela a tarefa quando sai de escopo, inclusive se `serve` for cancelado.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Atende salas no `listener` até ele falhar ou o futuro ser cancelado.
pub async fn serve(listener: tokio::net::TcpListener) -> std::io::Result<()> {
    let server = Server::default();

    // Avança a fila das salas quando a música acaba. Vive enquanto o servidor
    // estiver no ar.
    let ticker = server.clone();
    let _ticker = AbortOnDrop(tokio::spawn(async move {
        let mut every = tokio::time::interval(std::time::Duration::from_millis(500));
        loop {
            every.tick().await;
            let out = ticker.rooms.lock().expect("lock das salas").tick(now_ms());
            if !out.is_empty() {
                ticker.deliver(out);
            }
        }
    }));

    let app = Router::new()
        .route("/", get(|| async { "YTM Together: servidor de salas no ar" }))
        .route("/ws", get(ws_handler))
        .with_state(server);
    axum::serve(listener, app).await
}
