//! Protocolo da função "Ouvir Juntos".
//!
//! O áudio nunca trafega entre usuários: cada cliente toca a música na própria
//! conta do YouTube Music. O servidor só sincroniza estado (qual faixa, posição,
//! play/pause) e a fila da sala.
//!
//! Cada mensagem é um objeto JSON enviado num frame de texto do WebSocket.
//! O tamanho é verificado *antes* de interpretar o JSON, para que um cliente
//! não consiga forçar alocações sem limite.

use serde::{Deserialize, Serialize};

/// Tamanho máximo, em bytes, de uma mensagem do protocolo.
/// O servidor também deve configurar esse limite no próprio WebSocket,
/// para recusar o frame antes de montá-lo inteiro na memória.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// ID de um vídeo/faixa do YouTube Music (ex.: `dQw4w9WgXcQ`).
pub type VideoId = String;

/// Milissegundos desde a época Unix, no relógio do servidor.
pub type ServerMillis = u64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub video_id: VideoId,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueueMode {
    /// Os membros adicionam faixas à fila.
    Manual,
    /// O app do host repassa as recomendações do YouTube Music ("a seguir").
    Algorithm,
}

/// Estado de reprodução da sala. `position_ms` vale para o instante `at`;
/// o cliente calcula a posição atual somando o tempo decorrido desde então
/// (corrigido pela diferença de relógio medida com `Ping`/`Pong`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playback {
    pub track: Option<Track>,
    pub playing: bool,
    pub position_ms: u64,
    pub at: ServerMillis,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: u64,
    pub name: String,
    pub is_host: bool,
}

/// Cliente -> servidor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    CreateRoom { name: String },
    JoinRoom { code: String, name: String },
    LeaveRoom,
    Play { position_ms: u64 },
    Pause { position_ms: u64 },
    Seek { position_ms: u64 },
    Enqueue { track: Track },
    Skip,
    SetQueueMode { mode: QueueMode },
    /// O cliente terminou de carregar a faixa (usado para esperar anúncios).
    Ready { video_id: VideoId },
    Chat { text: String },
    /// Sincronização de relógio estilo NTP.
    Ping { client_sent: u64 },
}

/// Servidor -> cliente.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    RoomJoined {
        code: String,
        you: u64,
        members: Vec<Member>,
        playback: Playback,
        queue: Vec<Track>,
        mode: QueueMode,
    },
    MembersChanged { members: Vec<Member> },
    PlaybackChanged { playback: Playback },
    QueueChanged { queue: Vec<Track> },
    Chat { from: u64, text: String },
    Pong { client_sent: u64, server_time: ServerMillis },
    Error { message: String },
}

#[derive(Debug)]
pub enum DecodeError {
    TooLarge { len: usize },
    Invalid(serde_json::Error),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TooLarge { len } => write!(
                f,
                "mensagem com {len} bytes excede o limite de {MAX_MESSAGE_BYTES}"
            ),
            Self::Invalid(e) => write!(f, "mensagem inválida: {e}"),
        }
    }
}

impl std::error::Error for DecodeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::TooLarge { .. } => None,
            Self::Invalid(e) => Some(e),
        }
    }
}

/// Interpreta uma mensagem recebida, recusando-a se passar do limite.
/// Um excesso é um erro explícito, nunca um corte silencioso.
pub fn decode<T: for<'de> Deserialize<'de>>(bytes: &[u8]) -> Result<T, DecodeError> {
    if bytes.len() > MAX_MESSAGE_BYTES {
        return Err(DecodeError::TooLarge { len: bytes.len() });
    }
    serde_json::from_slice(bytes).map_err(DecodeError::Invalid)
}

/// Serializa uma mensagem para enviar num frame de texto.
pub fn encode<T: Serialize>(msg: &T) -> String {
    // Os tipos deste módulo só têm chaves de texto, então a serialização não falha.
    serde_json::to_string(msg).expect("mensagens do protocolo sempre serializam")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trip_client_message() {
        let msg = ClientMessage::JoinRoom {
            code: "ABC123".into(),
            name: "Ana".into(),
        };
        let back: ClientMessage = decode(encode(&msg).as_bytes()).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn wire_format_is_tagged() {
        assert_eq!(
            encode(&ClientMessage::Seek { position_ms: 42 }),
            r#"{"type":"seek","position_ms":42}"#
        );
    }

    #[test]
    fn rejects_oversized_message_before_parsing() {
        let big = vec![b' '; MAX_MESSAGE_BYTES + 1];
        let err = decode::<ClientMessage>(&big).unwrap_err();
        assert!(matches!(err, DecodeError::TooLarge { len } if len == MAX_MESSAGE_BYTES + 1));
    }

    #[test]
    fn accepts_message_at_exact_limit() {
        let msg = encode(&ClientMessage::Skip);
        let mut padded = msg.into_bytes();
        padded.resize(MAX_MESSAGE_BYTES, b' ');
        assert_eq!(decode::<ClientMessage>(&padded).unwrap(), ClientMessage::Skip);
    }

    #[test]
    fn rejects_unknown_type() {
        assert!(matches!(
            decode::<ClientMessage>(br#"{"type":"hack"}"#),
            Err(DecodeError::Invalid(_))
        ));
    }
}
