//! Regras das salas, sem rede: cada mensagem recebida vira uma lista de
//! mensagens a entregar. Assim dá para testar tudo sem abrir sockets.

use std::collections::{HashMap, VecDeque};

use protocol::{
    normalize_room_code, ClientMessage, ControlMode, Member, MemberId, Playback, QueueItem,
    ServerMessage, ServerMillis, Track, MAX_CHAT_CHARS, MAX_NAME_CHARS, MAX_QUEUE,
};

pub const MAX_ROOMS: usize = 200;
pub const MAX_MEMBERS: usize = 20;
/// Perto do fim da faixa, uma troca de música vinda de um cliente é o
/// "a seguir" automático do YouTube Music; com fila, a fila tem prioridade.
const AUTOPLAY_WINDOW_MS: u64 = 3_000;

/// Mensagens a entregar: (destinatário, mensagem).
pub type Outbox = Vec<(MemberId, ServerMessage)>;

struct Room {
    members: Vec<Member>,
    host: MemberId,
    playback: Playback,
    mode: ControlMode,
    queue: VecDeque<QueueItem>,
    next_item_id: u64,
    /// Quem votou para pular a música atual.
    skip_votes: Vec<MemberId>,
}

impl Room {
    /// Maioria simples: mais da metade da sala.
    fn votes_needed(&self) -> usize {
        self.members.len() / 2 + 1
    }

    fn skip_votes_msg(&self) -> ServerMessage {
        ServerMessage::SkipVotes {
            votes: self.skip_votes.clone(),
            needed: self.votes_needed(),
        }
    }

    /// A música mudou: os votos da anterior não valem mais.
    fn clear_votes(&mut self, out: &mut Outbox) {
        if !self.skip_votes.is_empty() {
            self.skip_votes.clear();
            let msg = self.skip_votes_msg();
            self.broadcast(out, None, &msg);
        }
    }

    /// Depois de um voto ou de alguém sair: pula se a maioria votou, senão
    /// mostra a contagem a todos.
    fn settle_votes(&mut self, now: ServerMillis, out: &mut Outbox) {
        if self.skip_votes.is_empty() {
            return;
        }
        if self.skip_votes.len() < self.votes_needed() {
            let msg = self.skip_votes_msg();
            self.broadcast(out, None, &msg);
            return;
        }
        // Com fila, pula para a próxima dela; sem fila, só o player do host
        // conhece o próximo do "a seguir".
        if !self.advance(now, out) {
            out.push((self.host, ServerMessage::SkipRequested));
            self.clear_votes(out);
        }
    }

    fn member_list(&self) -> Vec<Member> {
        self.members
            .iter()
            .map(|m| Member {
                is_host: m.id == self.host,
                ..m.clone()
            })
            .collect()
    }

    fn name_of(&self, id: MemberId) -> String {
        self.members
            .iter()
            .find(|m| m.id == id)
            .map(|m| m.name.clone())
            .unwrap_or_default()
    }

    fn can_control(&self, id: MemberId) -> bool {
        self.host == id || self.mode == ControlMode::Everyone
    }

    fn queue_list(&self) -> Vec<QueueItem> {
        self.queue.iter().cloned().collect()
    }

    fn broadcast(&self, out: &mut Outbox, except: Option<MemberId>, msg: &ServerMessage) {
        for m in &self.members {
            if Some(m.id) != except {
                out.push((m.id, msg.clone()));
            }
        }
    }

    /// A faixa atual está tocando e chegou (ou quase chegou) ao fim.
    fn track_ending(&self, now: ServerMillis, margin_ms: u64) -> bool {
        match &self.playback.track {
            Some(t) if self.playback.playing && t.duration_ms > 0 => {
                self.playback.position_at(now) + margin_ms >= t.duration_ms
            }
            _ => false,
        }
    }

    /// Toca a próxima da fila para todos (inclusive quem pediu).
    fn advance(&mut self, now: ServerMillis, out: &mut Outbox) -> bool {
        let Some(item) = self.queue.pop_front() else {
            return false;
        };
        self.playback = Playback {
            track: Some(item.track),
            playing: true,
            position_ms: 0,
            at: now,
        };
        let playback = self.playback.clone();
        self.broadcast(out, None, &ServerMessage::PlaybackChanged { playback, by: None });
        let queue = self.queue_list();
        self.broadcast(out, None, &ServerMessage::QueueChanged { queue });
        self.clear_votes(out);
        true
    }
}

#[derive(Default)]
pub struct Rooms {
    rooms: HashMap<String, Room>,
    member_room: HashMap<MemberId, String>,
}

fn error(to: MemberId, message: impl Into<String>) -> Outbox {
    vec![(to, ServerMessage::Error { message: message.into() })]
}

/// Tira espaços das pontas e caracteres de controle; recusa vazio ou longo demais.
fn clean_text(input: &str, max: usize) -> Option<String> {
    let s: String = input.chars().filter(|c| !c.is_control()).collect();
    let s = s.trim();
    (!s.is_empty() && s.chars().count() <= max).then(|| s.to_owned())
}

impl Rooms {
    pub fn room_count(&self) -> usize {
        self.rooms.len()
    }

    /// Trata uma mensagem do membro `from`. `new_code` gera códigos aleatórios.
    pub fn handle(
        &mut self,
        from: MemberId,
        msg: ClientMessage,
        now: ServerMillis,
        new_code: &mut dyn FnMut() -> String,
    ) -> Outbox {
        match msg {
            ClientMessage::Ping { client_sent } => vec![(
                from,
                ServerMessage::Pong {
                    client_sent,
                    server_time: now,
                },
            )],
            ClientMessage::CreateRoom { name } => self.create(from, &name, now, new_code),
            ClientMessage::JoinRoom { code, name } => self.join(from, &code, &name),
            ClientMessage::LeaveRoom => {
                let mut out = self.leave(from);
                out.push((from, ServerMessage::RoomLeft));
                out
            }
            ClientMessage::SetPlayback {
                track,
                playing,
                position_ms,
            } => self.set_playback(from, track, playing, position_ms, now),
            ClientMessage::SetMode { mode } => self.set_mode(from, mode),
            ClientMessage::Enqueue { track, next } => self.enqueue(from, track, next),
            ClientMessage::RemoveFromQueue { item_id } => self.remove_from_queue(from, item_id),
            ClientMessage::PlayNext => self.play_next(from, now),
            ClientMessage::VoteSkip => self.vote_skip(from, now),
            ClientMessage::Chat { text } => self.chat(from, &text),
        }
    }

    /// O membro se desconectou.
    pub fn disconnect(&mut self, id: MemberId) -> Outbox {
        self.leave(id)
    }

    /// Chamado periodicamente: quando a faixa acaba e há fila, toca a próxima.
    pub fn tick(&mut self, now: ServerMillis) -> Outbox {
        let mut out = Vec::new();
        for room in self.rooms.values_mut() {
            if !room.queue.is_empty() && room.track_ending(now, 0) {
                room.advance(now, &mut out);
            } else if !room.skip_votes.is_empty() && room.skip_votes.len() >= room.votes_needed() {
                // Alguém saiu e os votos restantes já são maioria.
                room.settle_votes(now, &mut out);
            }
        }
        out
    }

    fn room_of(&mut self, id: MemberId) -> Option<&mut Room> {
        let code = self.member_room.get(&id)?;
        self.rooms.get_mut(code)
    }

    fn create(
        &mut self,
        from: MemberId,
        name: &str,
        now: ServerMillis,
        new_code: &mut dyn FnMut() -> String,
    ) -> Outbox {
        let Some(name) = clean_text(name, MAX_NAME_CHARS) else {
            return error(from, format!("o nome precisa ter de 1 a {MAX_NAME_CHARS} caracteres"));
        };
        if self.rooms.len() >= MAX_ROOMS {
            return error(from, "o servidor está cheio, tente mais tarde");
        }
        let Some(code) = (0..20).map(|_| new_code()).find(|c| !self.rooms.contains_key(c)) else {
            return error(from, "não consegui gerar um código de sala");
        };

        let mut out = self.leave(from);
        let room = Room {
            members: vec![Member {
                id: from,
                name,
                is_host: true,
            }],
            host: from,
            playback: Playback::idle(now),
            mode: ControlMode::default(),
            queue: VecDeque::new(),
            next_item_id: 1,
            skip_votes: Vec::new(),
        };
        out.push((
            from,
            ServerMessage::RoomJoined {
                code: code.clone(),
                you: from,
                members: room.member_list(),
                playback: room.playback.clone(),
                mode: room.mode,
                queue: Vec::new(),
            },
        ));
        self.rooms.insert(code.clone(), room);
        self.member_room.insert(from, code);
        out
    }

    fn join(&mut self, from: MemberId, code: &str, name: &str) -> Outbox {
        let Some(name) = clean_text(name, MAX_NAME_CHARS) else {
            return error(from, format!("o nome precisa ter de 1 a {MAX_NAME_CHARS} caracteres"));
        };
        let Some(code) = normalize_room_code(code) else {
            return error(from, "código de sala inválido");
        };
        if self.member_room.get(&from) == Some(&code) {
            return error(from, "você já está nessa sala");
        }
        match self.rooms.get(&code) {
            None => return error(from, "sala não encontrada"),
            Some(r) if r.members.len() >= MAX_MEMBERS => return error(from, "a sala está cheia"),
            Some(_) => {}
        }

        let mut out = self.leave(from);
        let Some(room) = self.rooms.get_mut(&code) else {
            return error(from, "sala não encontrada");
        };
        room.members.push(Member {
            id: from,
            name,
            is_host: false,
        });
        let members = room.member_list();
        room.broadcast(
            &mut out,
            Some(from),
            &ServerMessage::MembersChanged {
                members: members.clone(),
            },
        );
        out.push((
            from,
            ServerMessage::RoomJoined {
                code: code.clone(),
                you: from,
                members,
                playback: room.playback.clone(),
                mode: room.mode,
                queue: room.queue_list(),
            },
        ));
        if !room.skip_votes.is_empty() {
            // Com mais gente, a maioria necessária muda.
            let msg = room.skip_votes_msg();
            room.broadcast(&mut out, None, &msg);
        }
        self.member_room.insert(from, code);
        out
    }

    /// Tira o membro da sala atual (se houver), passando o host adiante.
    fn leave(&mut self, id: MemberId) -> Outbox {
        let mut out = Vec::new();
        let Some(code) = self.member_room.remove(&id) else {
            return out;
        };
        let Some(room) = self.rooms.get_mut(&code) else {
            return out;
        };
        room.members.retain(|m| m.id != id);
        if room.members.is_empty() {
            self.rooms.remove(&code);
            return out;
        }
        if room.host == id {
            // O membro mais antigo vira o host.
            room.host = room.members[0].id;
        }
        let members = room.member_list();
        room.broadcast(&mut out, None, &ServerMessage::MembersChanged { members });
        // Com menos gente, o voto de quem saiu deixa de contar e a maioria
        // muda; se ela já foi atingida, o `tick` pula.
        room.skip_votes.retain(|v| *v != id);
        if !room.skip_votes.is_empty() {
            let msg = room.skip_votes_msg();
            room.broadcast(&mut out, None, &msg);
        }
        out
    }

    fn set_playback(
        &mut self,
        from: MemberId,
        track: Option<Track>,
        playing: bool,
        position_ms: u64,
        now: ServerMillis,
    ) -> Outbox {
        let Some(room) = self.room_of(from) else {
            return error(from, "você não está em uma sala");
        };
        if !room.can_control(from) {
            return error(from, "só o host controla a música");
        }
        if let Some(t) = &track {
            if let Err(e) = t.validate() {
                return error(from, e);
            }
        }
        let mut out = Vec::new();
        let new_track = track.as_ref().map(|t| &t.video_id)
            != room.playback.track.as_ref().map(|t| &t.video_id);
        if new_track && !room.queue.is_empty() && room.track_ending(now, AUTOPLAY_WINDOW_MS) {
            // A faixa acabou e o YouTube Music do cliente já pulou para a
            // recomendação dele: com fila, quem manda é a fila.
            room.advance(now, &mut out);
            return out;
        }
        room.playback = Playback {
            track,
            playing,
            position_ms,
            at: now,
        };
        let msg = ServerMessage::PlaybackChanged {
            playback: room.playback.clone(),
            by: Some(from),
        };
        room.broadcast(&mut out, Some(from), &msg);
        if new_track {
            room.clear_votes(&mut out);
        }
        out
    }

    fn set_mode(&mut self, from: MemberId, mode: ControlMode) -> Outbox {
        let Some(room) = self.room_of(from) else {
            return error(from, "você não está em uma sala");
        };
        if room.host != from {
            return error(from, "só o host muda quem controla");
        }
        room.mode = mode;
        let mut out = Vec::new();
        room.broadcast(&mut out, None, &ServerMessage::ModeChanged { mode });
        out
    }

    fn enqueue(&mut self, from: MemberId, track: Track, next: bool) -> Outbox {
        let Some(room) = self.room_of(from) else {
            return error(from, "você não está em uma sala");
        };
        if let Err(e) = track.validate() {
            return error(from, e);
        }
        if room.queue.len() >= MAX_QUEUE {
            return error(from, format!("a fila está cheia ({MAX_QUEUE} músicas)"));
        }
        let id = room.next_item_id;
        room.next_item_id += 1;
        let added_by_name = room.name_of(from);
        let item = QueueItem {
            id,
            track,
            added_by: from,
            added_by_name,
        };
        if next {
            room.queue.push_front(item);
        } else {
            room.queue.push_back(item);
        }
        let mut out = Vec::new();
        let queue = room.queue_list();
        room.broadcast(&mut out, None, &ServerMessage::QueueChanged { queue });
        out
    }

    fn remove_from_queue(&mut self, from: MemberId, item_id: u64) -> Outbox {
        let Some(room) = self.room_of(from) else {
            return error(from, "você não está em uma sala");
        };
        let Some(pos) = room.queue.iter().position(|i| i.id == item_id) else {
            return error(from, "essa música não está mais na fila");
        };
        if room.queue[pos].added_by != from && room.host != from {
            return error(from, "só quem adicionou ou o host pode tirar da fila");
        }
        room.queue.remove(pos);
        let mut out = Vec::new();
        let queue = room.queue_list();
        room.broadcast(&mut out, None, &ServerMessage::QueueChanged { queue });
        out
    }

    fn play_next(&mut self, from: MemberId, now: ServerMillis) -> Outbox {
        let Some(room) = self.room_of(from) else {
            return error(from, "você não está em uma sala");
        };
        if !room.can_control(from) {
            return error(from, "só o host controla a música");
        }
        let mut out = Vec::new();
        if !room.advance(now, &mut out) {
            return error(from, "a fila está vazia");
        }
        out
    }

    fn vote_skip(&mut self, from: MemberId, now: ServerMillis) -> Outbox {
        let Some(room) = self.room_of(from) else {
            return error(from, "você não está em uma sala");
        };
        if room.playback.track.is_none() {
            return error(from, "nada tocando para pular");
        }
        if room.skip_votes.contains(&from) {
            return error(from, "você já votou para pular esta música");
        }
        room.skip_votes.push(from);
        let mut out = Vec::new();
        room.settle_votes(now, &mut out);
        out
    }

    fn chat(&mut self, from: MemberId, text: &str) -> Outbox {
        let Some(text) = clean_text(text, MAX_CHAT_CHARS) else {
            return error(from, format!("mensagem vazia ou com mais de {MAX_CHAT_CHARS} caracteres"));
        };
        let Some(room) = self.room_of(from) else {
            return error(from, "você não está em uma sala");
        };
        let name = room.name_of(from);
        let mut out = Vec::new();
        room.broadcast(&mut out, None, &ServerMessage::Chat { from, name, text });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn codes() -> impl FnMut() -> String {
        let mut n: u8 = 0;
        move || {
            n += 1;
            format!("QRST{}{}", (b'A' + n / 8) as char, (b'A' + n % 8) as char)
        }
    }

    fn joined_code(out: &Outbox) -> String {
        out.iter()
            .find_map(|(_, m)| match m {
                ServerMessage::RoomJoined { code, .. } => Some(code.clone()),
                _ => None,
            })
            .expect("RoomJoined")
    }

    fn track(id: &str, duration_ms: u64) -> Track {
        Track {
            video_id: id.into(),
            title: format!("Faixa {id}"),
            artist: "Artista".into(),
            duration_ms,
            list_id: None,
        }
    }

    /// Sala com o host 1 e a membro 2 ("Ana").
    fn setup() -> (Rooms, String) {
        let mut rooms = Rooms::default();
        let mut gen = codes();
        let out = rooms.handle(1, ClientMessage::CreateRoom { name: "Host".into() }, 0, &mut gen);
        let code = joined_code(&out);
        let out = rooms.handle(
            2,
            ClientMessage::JoinRoom {
                code: code.to_lowercase(),
                name: "Ana".into(),
            },
            0,
            &mut gen,
        );
        assert!(out.iter().any(|(to, m)| *to == 1 && matches!(m, ServerMessage::MembersChanged { members } if members.len() == 2)));
        assert!(out.iter().any(|(to, m)| *to == 2 && matches!(m, ServerMessage::RoomJoined { .. })));
        (rooms, code)
    }

    fn play(rooms: &mut Rooms, from: MemberId, t: Option<Track>, position_ms: u64, now: i64) -> Outbox {
        rooms.handle(
            from,
            ClientMessage::SetPlayback {
                track: t,
                playing: true,
                position_ms,
            },
            now,
            &mut codes(),
        )
    }

    fn is_error(out: &Outbox, to: MemberId) -> bool {
        matches!(&out[..], [(id, ServerMessage::Error { .. })] if *id == to)
    }

    fn queue_ids(out: &Outbox, to: MemberId) -> Option<Vec<String>> {
        out.iter().rev().find_map(|(id, m)| match m {
            ServerMessage::QueueChanged { queue } if *id == to => {
                Some(queue.iter().map(|i| i.track.video_id.clone()).collect())
            }
            _ => None,
        })
    }

    fn now_playing(out: &Outbox, to: MemberId) -> Option<(String, Option<MemberId>)> {
        out.iter().find_map(|(id, m)| match m {
            ServerMessage::PlaybackChanged { playback, by } if *id == to => {
                Some((playback.track.as_ref()?.video_id.clone(), *by))
            }
            _ => None,
        })
    }

    #[test]
    fn host_playback_reaches_members_only() {
        let (mut rooms, _) = setup();
        let out = play(&mut rooms, 1, Some(track("aaa", 0)), 5_000, 1_000);
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], (2, ServerMessage::PlaybackChanged { playback, by: Some(1) }) if playback.at == 1_000 && playback.position_ms == 5_000));
    }

    #[test]
    fn host_mode_blocks_members_everyone_mode_allows() {
        let (mut rooms, _) = setup();
        assert!(is_error(&play(&mut rooms, 2, None, 0, 0), 2));

        // Só o host muda o modo.
        let out = rooms.handle(2, ClientMessage::SetMode { mode: ControlMode::Everyone }, 0, &mut codes());
        assert!(is_error(&out, 2));
        let out = rooms.handle(1, ClientMessage::SetMode { mode: ControlMode::Everyone }, 0, &mut codes());
        assert_eq!(out.len(), 2);

        let out = play(&mut rooms, 2, Some(track("bbb", 0)), 0, 0);
        assert_eq!(now_playing(&out, 1), Some(("bbb".into(), Some(2))));
    }

    #[test]
    fn late_joiner_gets_current_playback_mode_and_queue() {
        let (mut rooms, code) = setup();
        play(&mut rooms, 1, Some(track("aaa", 0)), 0, 500);
        rooms.handle(2, ClientMessage::Enqueue { track: track("qqq", 0), next: false }, 600, &mut codes());
        let out = rooms.handle(3, ClientMessage::JoinRoom { code, name: "Bia".into() }, 900, &mut codes());
        assert!(out.iter().any(|(to, m)| *to == 3
            && matches!(m, ServerMessage::RoomJoined { playback, mode: ControlMode::Host, queue, .. }
                if playback.track.is_some() && playback.at == 500 && queue.len() == 1)));
    }

    #[test]
    fn anyone_enqueues_only_adder_or_host_removes() {
        let (mut rooms, code) = setup();
        rooms.handle(3, ClientMessage::JoinRoom { code, name: "Bia".into() }, 0, &mut codes());
        let out = rooms.handle(2, ClientMessage::Enqueue { track: track("aaa", 0), next: false }, 0, &mut codes());
        assert_eq!(queue_ids(&out, 3), Some(vec!["aaa".into()]));
        let item_id = match &out[0].1 {
            ServerMessage::QueueChanged { queue } => {
                assert_eq!(queue[0].added_by_name, "Ana");
                queue[0].id
            }
            other => panic!("{other:?}"),
        };

        // Bia não adicionou e não é host.
        assert!(is_error(&rooms.handle(3, ClientMessage::RemoveFromQueue { item_id }, 0, &mut codes()), 3));
        // O host pode.
        let out = rooms.handle(1, ClientMessage::RemoveFromQueue { item_id }, 0, &mut codes());
        assert_eq!(queue_ids(&out, 2), Some(vec![]));
    }

    #[test]
    fn play_next_goes_to_front_of_queue() {
        let (mut rooms, _) = setup();
        rooms.handle(2, ClientMessage::Enqueue { track: track("aaa", 0), next: false }, 0, &mut codes());
        rooms.handle(2, ClientMessage::Enqueue { track: track("bbb", 0), next: false }, 0, &mut codes());
        let out = rooms.handle(2, ClientMessage::Enqueue { track: track("ccc", 0), next: true }, 0, &mut codes());
        assert_eq!(queue_ids(&out, 1), Some(vec!["ccc".into(), "aaa".into(), "bbb".into()]));
    }

    #[test]
    fn rejects_invalid_track_and_full_queue() {
        let (mut rooms, _) = setup();
        let mut bad = track("aaa", 0);
        bad.video_id = "<script>".into();
        assert!(is_error(&rooms.handle(2, ClientMessage::Enqueue { track: bad, next: false }, 0, &mut codes()), 2));
        for _ in 0..MAX_QUEUE {
            rooms.handle(2, ClientMessage::Enqueue { track: track("aaa", 0), next: false }, 0, &mut codes());
        }
        assert!(is_error(&rooms.handle(2, ClientMessage::Enqueue { track: track("aaa", 0), next: false }, 0, &mut codes()), 2));
    }

    #[test]
    fn play_next_goes_to_everyone_including_requester() {
        let (mut rooms, _) = setup();
        assert!(is_error(&rooms.handle(1, ClientMessage::PlayNext, 0, &mut codes()), 1));
        rooms.handle(2, ClientMessage::Enqueue { track: track("qqq", 0), next: false }, 0, &mut codes());
        // Ana não controla no modo host.
        assert!(is_error(&rooms.handle(2, ClientMessage::PlayNext, 0, &mut codes()), 2));

        let out = rooms.handle(1, ClientMessage::PlayNext, 1_000, &mut codes());
        assert_eq!(now_playing(&out, 1), Some(("qqq".into(), None)));
        assert_eq!(now_playing(&out, 2), Some(("qqq".into(), None)));
        assert_eq!(queue_ids(&out, 2), Some(vec![]));
    }

    #[test]
    fn queue_advances_when_track_ends() {
        let (mut rooms, _) = setup();
        play(&mut rooms, 1, Some(track("aaa", 10_000)), 0, 0);
        rooms.handle(2, ClientMessage::Enqueue { track: track("qqq", 0), next: false }, 0, &mut codes());
        assert!(rooms.tick(9_000).is_empty());
        let out = rooms.tick(10_000);
        assert_eq!(now_playing(&out, 1), Some(("qqq".into(), None)));
        // A faixa da fila ainda não tem duração: não avança de novo.
        assert!(rooms.tick(100_000).is_empty());
    }

    #[test]
    fn autoplay_at_track_end_yields_to_queue() {
        let (mut rooms, _) = setup();
        play(&mut rooms, 1, Some(track("aaa", 10_000)), 0, 0);
        rooms.handle(2, ClientMessage::Enqueue { track: track("qqq", 0), next: false }, 0, &mut codes());
        // O YouTube Music do host pulou sozinho para "zzz" no fim da faixa.
        let out = play(&mut rooms, 1, Some(track("zzz", 0)), 0, 9_500);
        assert_eq!(now_playing(&out, 1), Some(("qqq".into(), None)));
        // No meio da faixa, trocar de música é uma escolha e vale.
        let out = play(&mut rooms, 1, Some(track("yyy", 0)), 0, 9_600);
        assert_eq!(now_playing(&out, 2), Some(("yyy".into(), Some(1))));
    }

    #[test]
    fn host_leaving_promotes_next_member() {
        let (mut rooms, _) = setup();
        let out = rooms.disconnect(1);
        assert!(matches!(&out[..], [(2, ServerMessage::MembersChanged { members })] if members[0].id == 2 && members[0].is_host));
        assert!(play(&mut rooms, 2, None, 0, 0).is_empty());
    }

    #[test]
    fn empty_room_is_removed() {
        let (mut rooms, code) = setup();
        rooms.handle(2, ClientMessage::LeaveRoom, 0, &mut codes());
        rooms.disconnect(1);
        assert_eq!(rooms.room_count(), 0);
        let out = rooms.handle(3, ClientMessage::JoinRoom { code, name: "Bia".into() }, 0, &mut codes());
        assert!(is_error(&out, 3));
    }

    #[test]
    fn rejects_bad_names_and_codes() {
        let mut rooms = Rooms::default();
        assert!(is_error(&rooms.handle(1, ClientMessage::CreateRoom { name: "  \n ".into() }, 0, &mut codes()), 1));
        assert!(is_error(
            &rooms.handle(1, ClientMessage::CreateRoom { name: "x".repeat(MAX_NAME_CHARS + 1) }, 0, &mut codes()),
            1
        ));
        assert!(is_error(
            &rooms.handle(1, ClientMessage::JoinRoom { code: "nope".into(), name: "A".into() }, 0, &mut codes()),
            1
        ));
    }

    #[test]
    fn room_capacity_is_enforced() {
        let (mut rooms, code) = setup();
        for id in 3..=MAX_MEMBERS as u64 {
            rooms.handle(id, ClientMessage::JoinRoom { code: code.clone(), name: "M".into() }, 0, &mut codes());
        }
        let out = rooms.handle(999, ClientMessage::JoinRoom { code, name: "Extra".into() }, 0, &mut codes());
        assert!(is_error(&out, 999));
    }

    fn host_plays(rooms: &mut Rooms, id: &str) {
        let msg = ClientMessage::SetPlayback {
            track: Some(track(id, 200_000)),
            playing: true,
            position_ms: 0,
        };
        rooms.handle(1, msg, 0, &mut codes());
    }

    fn votes(out: &Outbox, to: MemberId) -> Option<(usize, usize)> {
        out.iter().rev().find_map(|(id, m)| match m {
            ServerMessage::SkipVotes { votes, needed } if *id == to => Some((votes.len(), *needed)),
            _ => None,
        })
    }

    #[test]
    fn skip_needs_majority_and_asks_host_without_queue() {
        let (mut rooms, code) = setup();
        rooms.handle(3, ClientMessage::JoinRoom { code, name: "Bia".into() }, 0, &mut codes());
        // Nada tocando: não há o que pular.
        assert!(is_error(&rooms.handle(2, ClientMessage::VoteSkip, 0, &mut codes()), 2));
        host_plays(&mut rooms, "aaa");

        // 3 pessoas: precisa de 2 votos.
        let out = rooms.handle(2, ClientMessage::VoteSkip, 0, &mut codes());
        assert_eq!(votes(&out, 3), Some((1, 2)));
        assert!(is_error(&rooms.handle(2, ClientMessage::VoteSkip, 0, &mut codes()), 2));

        // Segundo voto, fila vazia: o host pula no player dele.
        let out = rooms.handle(3, ClientMessage::VoteSkip, 0, &mut codes());
        assert!(out.iter().any(|(to, m)| *to == 1 && matches!(m, ServerMessage::SkipRequested)));
        assert!(!out.iter().any(|(to, m)| *to != 1 && matches!(m, ServerMessage::SkipRequested)));
        assert_eq!(votes(&out, 2), Some((0, 2)));
    }

    #[test]
    fn skip_with_queue_plays_next_and_votes_reset_on_new_track() {
        let (mut rooms, _) = setup();
        host_plays(&mut rooms, "aaa");
        rooms.handle(2, ClientMessage::Enqueue { track: track("qqq", 0), next: false }, 0, &mut codes());
        // 2 pessoas: precisa das duas.
        let out = rooms.handle(2, ClientMessage::VoteSkip, 0, &mut codes());
        assert_eq!(votes(&out, 1), Some((1, 2)));
        // A música mudou: o voto antigo não vale mais.
        host_plays(&mut rooms, "bbb");
        let out = rooms.handle(2, ClientMessage::VoteSkip, 0, &mut codes());
        assert_eq!(votes(&out, 1), Some((1, 2)));
        let out = rooms.handle(1, ClientMessage::VoteSkip, 0, &mut codes());
        assert_eq!(now_playing(&out, 2), Some(("qqq".into(), None)));
        assert_eq!(votes(&out, 2), Some((0, 2)));
    }

    #[test]
    fn leaving_can_complete_the_majority() {
        let (mut rooms, code) = setup();
        rooms.handle(3, ClientMessage::JoinRoom { code, name: "Bia".into() }, 0, &mut codes());
        host_plays(&mut rooms, "aaa");
        rooms.handle(2, ClientMessage::VoteSkip, 0, &mut codes());
        // Bia sai: com 2 pessoas, 1 voto ainda não é maioria.
        let out = rooms.disconnect(3);
        assert_eq!(votes(&out, 1), Some((1, 2)));
        assert!(rooms.tick(1_000).is_empty());
        // O host vota: maioria.
        let out = rooms.handle(1, ClientMessage::VoteSkip, 0, &mut codes());
        assert!(out.iter().any(|(to, m)| *to == 1 && matches!(m, ServerMessage::SkipRequested)));
    }

    #[test]
    fn chat_goes_to_everyone_with_name() {
        let (mut rooms, _) = setup();
        let out = rooms.handle(2, ClientMessage::Chat { text: " oi! ".into() }, 0, &mut codes());
        assert_eq!(out.len(), 2);
        assert!(out.iter().all(|(_, m)| matches!(m, ServerMessage::Chat { name, text, .. } if name == "Ana" && text == "oi!")));
    }

    #[test]
    fn switching_rooms_leaves_the_old_one() {
        let (mut rooms, _) = setup();
        let mut gen = || "NEWRMA".to_string();
        let out = rooms.handle(2, ClientMessage::CreateRoom { name: "Ana".into() }, 0, &mut gen);
        assert!(out.iter().any(|(to, m)| *to == 1 && matches!(m, ServerMessage::MembersChanged { members } if members.len() == 1)));
        assert_eq!(rooms.room_count(), 2);
    }
}
