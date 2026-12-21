//! Regras das salas, sem rede: cada mensagem recebida vira uma lista de
//! mensagens a entregar. Assim dá para testar tudo sem abrir sockets.

use std::collections::HashMap;

use protocol::{
    normalize_room_code, ClientMessage, Member, MemberId, Playback, ServerMessage, ServerMillis,
    MAX_CHAT_CHARS, MAX_NAME_CHARS,
};

pub const MAX_ROOMS: usize = 200;
pub const MAX_MEMBERS: usize = 20;

/// Mensagens a entregar: (destinatário, mensagem).
pub type Outbox = Vec<(MemberId, ServerMessage)>;

struct Room {
    members: Vec<Member>,
    host: MemberId,
    playback: Playback,
}

impl Room {
    fn member_list(&self) -> Vec<Member> {
        self.members
            .iter()
            .map(|m| Member {
                is_host: m.id == self.host,
                ..m.clone()
            })
            .collect()
    }

    fn broadcast(&self, out: &mut Outbox, except: Option<MemberId>, msg: &ServerMessage) {
        for m in &self.members {
            if Some(m.id) != except {
                out.push((m.id, msg.clone()));
            }
        }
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
            ClientMessage::Chat { text } => self.chat(from, &text),
        }
    }

    /// O membro se desconectou.
    pub fn disconnect(&mut self, id: MemberId) -> Outbox {
        self.leave(id)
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
        };
        out.push((
            from,
            ServerMessage::RoomJoined {
                code: code.clone(),
                you: from,
                members: room.member_list(),
                playback: room.playback.clone(),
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
            },
        ));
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
        out
    }

    fn set_playback(
        &mut self,
        from: MemberId,
        track: Option<protocol::Track>,
        playing: bool,
        position_ms: u64,
        now: ServerMillis,
    ) -> Outbox {
        let Some(room) = self.member_room.get(&from).and_then(|c| self.rooms.get_mut(c)) else {
            return error(from, "você não está em uma sala");
        };
        if room.host != from {
            return error(from, "só o host controla a música");
        }
        if let Some(t) = &track {
            if let Err(e) = t.validate() {
                return error(from, e);
            }
        }
        room.playback = Playback {
            track,
            playing,
            position_ms,
            at: now,
        };
        let mut out = Vec::new();
        let msg = ServerMessage::PlaybackChanged {
            playback: room.playback.clone(),
        };
        room.broadcast(&mut out, Some(from), &msg);
        out
    }

    fn chat(&mut self, from: MemberId, text: &str) -> Outbox {
        let Some(room) = self.member_room.get(&from).and_then(|c| self.rooms.get(c)) else {
            return error(from, "você não está em uma sala");
        };
        let Some(text) = clean_text(text, MAX_CHAT_CHARS) else {
            return error(from, format!("mensagem vazia ou com mais de {MAX_CHAT_CHARS} caracteres"));
        };
        let name = room
            .members
            .iter()
            .find(|m| m.id == from)
            .map(|m| m.name.clone())
            .unwrap_or_default();
        let mut out = Vec::new();
        room.broadcast(&mut out, None, &ServerMessage::Chat { from, name, text });
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use protocol::Track;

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

    fn track() -> Track {
        Track {
            video_id: "dQw4w9WgXcQ".into(),
            title: "Never Gonna Give You Up".into(),
            artist: "Rick Astley".into(),
            duration_ms: 213_000,
        }
    }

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

    #[test]
    fn host_playback_reaches_members_only() {
        let (mut rooms, _) = setup();
        let out = rooms.handle(
            1,
            ClientMessage::SetPlayback {
                track: Some(track()),
                playing: true,
                position_ms: 5_000,
            },
            1_000,
            &mut codes(),
        );
        assert_eq!(out.len(), 1);
        assert!(matches!(&out[0], (2, ServerMessage::PlaybackChanged { playback }) if playback.at == 1_000 && playback.position_ms == 5_000));
    }

    #[test]
    fn non_host_cannot_control() {
        let (mut rooms, _) = setup();
        let out = rooms.handle(
            2,
            ClientMessage::SetPlayback {
                track: None,
                playing: false,
                position_ms: 0,
            },
            0,
            &mut codes(),
        );
        assert!(matches!(&out[..], [(2, ServerMessage::Error { .. })]));
    }

    #[test]
    fn late_joiner_gets_current_playback() {
        let (mut rooms, code) = setup();
        rooms.handle(
            1,
            ClientMessage::SetPlayback {
                track: Some(track()),
                playing: true,
                position_ms: 0,
            },
            500,
            &mut codes(),
        );
        let out = rooms.handle(3, ClientMessage::JoinRoom { code, name: "Bia".into() }, 900, &mut codes());
        assert!(out.iter().any(|(to, m)| *to == 3
            && matches!(m, ServerMessage::RoomJoined { playback, .. } if playback.track.is_some() && playback.at == 500)));
    }

    #[test]
    fn host_leaving_promotes_next_member() {
        let (mut rooms, _) = setup();
        let out = rooms.disconnect(1);
        assert!(matches!(&out[..], [(2, ServerMessage::MembersChanged { members })] if members[0].id == 2 && members[0].is_host));
        // O novo host agora controla.
        let out = rooms.handle(
            2,
            ClientMessage::SetPlayback {
                track: None,
                playing: false,
                position_ms: 0,
            },
            0,
            &mut codes(),
        );
        assert!(out.is_empty());
    }

    #[test]
    fn empty_room_is_removed() {
        let (mut rooms, code) = setup();
        rooms.handle(2, ClientMessage::LeaveRoom, 0, &mut codes());
        rooms.disconnect(1);
        assert_eq!(rooms.room_count(), 0);
        let out = rooms.handle(3, ClientMessage::JoinRoom { code, name: "Bia".into() }, 0, &mut codes());
        assert!(matches!(&out[..], [(3, ServerMessage::Error { .. })]));
    }

    #[test]
    fn rejects_bad_names_and_codes() {
        let mut rooms = Rooms::default();
        let out = rooms.handle(1, ClientMessage::CreateRoom { name: "  \n ".into() }, 0, &mut codes());
        assert!(matches!(&out[..], [(1, ServerMessage::Error { .. })]));
        let out = rooms.handle(1, ClientMessage::CreateRoom { name: "x".repeat(MAX_NAME_CHARS + 1) }, 0, &mut codes());
        assert!(matches!(&out[..], [(1, ServerMessage::Error { .. })]));
        let out = rooms.handle(1, ClientMessage::JoinRoom { code: "nope".into(), name: "A".into() }, 0, &mut codes());
        assert!(matches!(&out[..], [(1, ServerMessage::Error { .. })]));
    }

    #[test]
    fn room_capacity_is_enforced() {
        let (mut rooms, code) = setup();
        for id in 3..=MAX_MEMBERS as u64 {
            rooms.handle(id, ClientMessage::JoinRoom { code: code.clone(), name: "M".into() }, 0, &mut codes());
        }
        let out = rooms.handle(999, ClientMessage::JoinRoom { code, name: "Extra".into() }, 0, &mut codes());
        assert!(matches!(&out[..], [(999, ServerMessage::Error { .. })]));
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
        // O host da sala antiga é avisado de que Ana saiu.
        assert!(out.iter().any(|(to, m)| *to == 1 && matches!(m, ServerMessage::MembersChanged { members } if members.len() == 1)));
        assert_eq!(rooms.room_count(), 2);
    }
}
