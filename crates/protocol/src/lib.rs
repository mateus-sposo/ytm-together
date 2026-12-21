//! Protocolo da função "Ouvir Juntos".
//!
//! O áudio nunca trafega entre usuários: cada cliente toca a música na própria
//! conta do YouTube Music. O servidor só sincroniza estado (qual faixa, posição,
//! play/pause) e a lista de membros.
//!
//! Nesta versão o **host controla** a sala: o app do host envia o estado do
//! player dele (`SetPlayback`) e os outros membros seguem. Como o próximo
//! som vem do "a seguir" do YouTube Music do host, a sala ouve as
//! recomendações do algoritmo sem precisar de uma fila própria.
//!
//! Cada mensagem é um objeto JSON enviado num frame de texto do WebSocket.
//! O tamanho é verificado *antes* de interpretar o JSON, para que um cliente
//! não consiga forçar alocações sem limite.

use serde::{Deserialize, Serialize};

/// Tamanho máximo, em bytes, de uma mensagem do protocolo.
/// O servidor e o app também configuram esse limite no próprio WebSocket,
/// para recusar o frame antes de montá-lo inteiro na memória.
pub const MAX_MESSAGE_BYTES: usize = 16 * 1024;

/// Limites de texto, em caracteres.
pub const MAX_NAME_CHARS: usize = 32;
pub const MAX_CHAT_CHARS: usize = 500;
pub const MAX_TRACK_TEXT_CHARS: usize = 300;

/// Código de uma sala: 6 caracteres de `ROOM_CODE_ALPHABET`.
pub const ROOM_CODE_LEN: usize = 6;
/// Sem 0/O e 1/I/L, que se confundem ao ditar o código para um amigo.
pub const ROOM_CODE_ALPHABET: &[u8] = b"ABCDEFGHJKMNPQRSTUVWXYZ23456789";

/// ID de um vídeo/faixa do YouTube Music (ex.: `dQw4w9WgXcQ`).
pub type VideoId = String;

/// Milissegundos desde a época Unix, no relógio do servidor.
pub type ServerMillis = i64;

/// ID de um membro, único dentro do servidor.
pub type MemberId = u64;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Track {
    pub video_id: VideoId,
    pub title: String,
    pub artist: String,
    pub duration_ms: u64,
    /// Playlist ou mix em que a faixa está tocando (`list=` do endereço), para
    /// quem segue abrir a faixa dentro da mesma lista.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub list_id: Option<String>,
}

/// IDs do YouTube: letras, números, `-` e `_`.
pub fn is_valid_youtube_id(id: &str, max_len: usize) -> bool {
    !id.is_empty()
        && id.len() <= max_len
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

impl Track {
    pub fn validate(&self) -> Result<(), String> {
        if !is_valid_youtube_id(&self.video_id, 32) {
            return Err("video_id inválido".into());
        }
        if let Some(list) = &self.list_id {
            if !is_valid_youtube_id(list, 64) {
                return Err("list_id inválido".into());
            }
        }
        for (field, text) in [("title", &self.title), ("artist", &self.artist)] {
            if text.chars().count() > MAX_TRACK_TEXT_CHARS {
                return Err(format!("{field} longo demais"));
            }
        }
        Ok(())
    }
}

/// Estado de reprodução da sala. `position_ms` vale para o instante `at`;
/// quem recebe calcula a posição atual somando o tempo decorrido desde então
/// (corrigido pela diferença de relógio medida com `Ping`/`Pong`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Playback {
    pub track: Option<Track>,
    pub playing: bool,
    pub position_ms: u64,
    pub at: ServerMillis,
}

impl Playback {
    pub fn idle(at: ServerMillis) -> Self {
        Self {
            track: None,
            playing: false,
            position_ms: 0,
            at,
        }
    }

    /// Posição esperada no instante `now` (mesmo relógio de `at`).
    pub fn position_at(&self, now: ServerMillis) -> u64 {
        if !self.playing {
            return self.position_ms;
        }
        let elapsed = u64::try_from(now - self.at).unwrap_or(0);
        let pos = self.position_ms.saturating_add(elapsed);
        match &self.track {
            Some(t) if t.duration_ms > 0 => pos.min(t.duration_ms),
            _ => pos,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    pub id: MemberId,
    pub name: String,
    pub is_host: bool,
}

/// Quem pode mudar a música da sala.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ControlMode {
    /// Só o host troca, pausa e pula; os outros seguem.
    #[default]
    Host,
    /// Qualquer membro pode trocar, pausar e pular.
    Everyone,
}

/// Máximo de músicas na fila de uma sala.
pub const MAX_QUEUE: usize = 100;

/// Uma música na fila colaborativa.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueueItem {
    /// ID do item na fila (não da música): a mesma música pode entrar duas vezes.
    pub id: u64,
    pub track: Track,
    pub added_by: MemberId,
    pub added_by_name: String,
}

/// Cliente -> servidor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    CreateRoom { name: String },
    JoinRoom { code: String, name: String },
    LeaveRoom,
    /// Estado atual do player de quem pode controlar (host, ou todos no modo `Everyone`).
    SetPlayback {
        track: Option<Track>,
        playing: bool,
        position_ms: u64,
    },
    /// Só o host.
    SetMode { mode: ControlMode },
    /// Qualquer membro adiciona uma música ao fim da fila.
    Enqueue {
        track: Track,
        /// `true`: entra na frente ("Tocar a seguir"); `false`: no fim.
        #[serde(default)]
        next: bool,
    },
    /// Quem adicionou o item, ou o host.
    RemoveFromQueue { item_id: u64 },
    /// Quem pode controlar: toca agora a próxima música da fila.
    PlayNext,
    /// Qualquer membro vota para pular a música atual. Com a maioria, pula.
    VoteSkip,
    Chat { text: String },
    /// Sincronização de relógio estilo NTP.
    Ping { client_sent: i64 },
}

/// Servidor -> cliente.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    RoomJoined {
        code: String,
        you: MemberId,
        members: Vec<Member>,
        playback: Playback,
        mode: ControlMode,
        queue: Vec<QueueItem>,
    },
    RoomLeft,
    MembersChanged { members: Vec<Member> },
    /// `by` é quem mudou; `None` quando foi o servidor (fila avançou sozinha).
    PlaybackChanged {
        playback: Playback,
        by: Option<MemberId>,
    },
    ModeChanged { mode: ControlMode },
    QueueChanged { queue: Vec<QueueItem> },
    /// Votos para pular a música atual (zera quando a música muda).
    SkipVotes { votes: Vec<MemberId>, needed: usize },
    /// Só para o host: a maioria votou e a fila está vazia, então o player
    /// dele pula para a próxima do "a seguir".
    SkipRequested,
    Chat { from: MemberId, name: String, text: String },
    Pong { client_sent: i64, server_time: ServerMillis },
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

/// Normaliza um código digitado pelo usuário (`abc 123` -> `ABC123`).
pub fn normalize_room_code(input: &str) -> Option<String> {
    let code: String = input
        .chars()
        .filter(|c| !c.is_whitespace() && *c != '-')
        .map(|c| c.to_ascii_uppercase())
        .collect();
    let ok = code.len() == ROOM_CODE_LEN && code.bytes().all(|b| ROOM_CODE_ALPHABET.contains(&b));
    ok.then_some(code)
}

/// Estima a diferença entre o relógio do servidor e o local a partir de
/// pares `Ping`/`Pong`, preferindo a amostra com menor tempo de ida e volta.
#[derive(Debug, Default, Clone)]
pub struct ClockSync {
    best: Option<(i64, i64)>, // (rtt, offset)
}

impl ClockSync {
    /// `sent` e `received` no relógio local; `server_time` no do servidor.
    pub fn add_sample(&mut self, sent: i64, server_time: i64, received: i64) {
        let rtt = received - sent;
        if rtt < 0 {
            return;
        }
        let offset = server_time - (sent + rtt / 2);
        if self.best.map_or(true, |(best_rtt, _)| rtt <= best_rtt) {
            self.best = Some((rtt, offset));
        }
    }

    /// `servidor - local`, em ms. Zero até a primeira amostra.
    pub fn offset(&self) -> i64 {
        self.best.map_or(0, |(_, o)| o)
    }

    pub fn to_local(&self, server_ms: i64) -> i64 {
        server_ms - self.offset()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Track {
        Track {
            video_id: "dQw4w9WgXcQ".into(),
            title: "Never Gonna Give You Up".into(),
            artist: "Rick Astley".into(),
            duration_ms: 213_000,
            list_id: Some("RDAMVMdQw4w9WgXcQ".into()),
        }
    }

    #[test]
    fn round_trip_client_message() {
        let msg = ClientMessage::JoinRoom {
            code: "ABC234".into(),
            name: "Ana".into(),
        };
        let back: ClientMessage = decode(encode(&msg).as_bytes()).unwrap();
        assert_eq!(back, msg);
    }

    #[test]
    fn wire_format_is_tagged() {
        assert_eq!(
            encode(&ClientMessage::Ping { client_sent: 42 }),
            r#"{"type":"ping","client_sent":42}"#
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
        let mut padded = encode(&ClientMessage::LeaveRoom).into_bytes();
        padded.resize(MAX_MESSAGE_BYTES, b' ');
        assert_eq!(decode::<ClientMessage>(&padded).unwrap(), ClientMessage::LeaveRoom);
    }

    #[test]
    fn rejects_unknown_type() {
        assert!(matches!(
            decode::<ClientMessage>(br#"{"type":"hack"}"#),
            Err(DecodeError::Invalid(_))
        ));
    }

    #[test]
    fn position_advances_only_while_playing() {
        let mut p = Playback {
            track: Some(track()),
            playing: true,
            position_ms: 10_000,
            at: 1_000,
        };
        assert_eq!(p.position_at(6_000), 15_000);
        // Não passa do fim da faixa nem volta no tempo.
        assert_eq!(p.position_at(10_000_000), 213_000);
        assert_eq!(p.position_at(0), 10_000);
        p.playing = false;
        assert_eq!(p.position_at(6_000), 10_000);
    }

    #[test]
    fn room_codes_are_normalized() {
        assert_eq!(normalize_room_code(" abc-234 ").as_deref(), Some("ABC234"));
        assert_eq!(normalize_room_code("ABC23"), None);
        assert_eq!(normalize_room_code("ABC230"), None); // 0 não existe no alfabeto
    }

    #[test]
    fn track_validation() {
        assert!(track().validate().is_ok());
        let mut t = track();
        t.video_id = "x\"><img".into();
        assert!(t.validate().is_err());
        let mut t = track();
        t.title = "a".repeat(MAX_TRACK_TEXT_CHARS + 1);
        assert!(t.validate().is_err());
        let mut t = track();
        t.list_id = Some("PL&x=1".into());
        assert!(t.validate().is_err());
        // Faixa sem lista (ex.: adicionada à fila por link) também vale.
        let t: Track = serde_json::from_str(r#"{"video_id":"abc","title":"T","artist":"A","duration_ms":0}"#).unwrap();
        assert_eq!(t.list_id, None);
    }

    #[test]
    fn clock_sync_prefers_lowest_rtt() {
        let mut c = ClockSync::default();
        assert_eq!(c.offset(), 0);
        // Servidor 500 ms à frente; ida e volta de 100 ms.
        c.add_sample(1_000, 1_550, 1_100);
        assert_eq!(c.offset(), 500);
        // Amostra ruim (RTT 1 s, assimétrica) é ignorada.
        c.add_sample(2_000, 2_900, 3_000);
        assert_eq!(c.offset(), 500);
        assert_eq!(c.to_local(10_500), 10_000);
    }
}
