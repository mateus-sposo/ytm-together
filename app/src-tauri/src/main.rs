// Sem janela de console no executável de release do Windows.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod discord;
mod host;
mod player;
mod room;

use std::sync::Mutex;

use discord::Discord;
use player::NowPlaying;
use protocol::{ClientMessage, ControlMode, Track};
use room::{RoomState, RoomView, Target};
use tauri::{
    AppHandle, Manager, RunEvent, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder,
};

const YTM_URL: &str = "https://music.youtube.com/";
const BRIDGE_JS: &str = include_str!("bridge.js");
const APP_NAME: &str = "YTM Together";

/// ID do aplicativo "YTM Together" no Discord Developer Portal (não é segredo).
/// Pode ser trocado em tempo de execução com a variável YTM_DISCORD_CLIENT_ID.
const DISCORD_CLIENT_ID: &str = "1584464997348806780";

#[derive(Default)]
struct AppState {
    now_playing: Mutex<Option<NowPlaying>>,
    /// `Option` para poder ser retirado e encerrado na saída do app.
    discord: Mutex<Option<Discord>>,
    room: Mutex<RoomState>,
    /// Servidor de salas embutido (sobe quando você cria uma sala).
    host: Mutex<host::Host>,
}

/// Se você pode controlar a sala, envia o estado do seu player aos amigos.
fn share_with_room(handle: &AppHandle, app: &AppState, previous: Option<&NowPlaying>, np: &NowPlaying) {
    let target = {
        let Ok(mut room) = app.room.lock() else { return };
        room.share(previous, np)
    };
    if let Some(t) = target {
        room::push_target(handle, Some(&t));
    }
}

/// Envia uma mensagem à sala e devolve o erro para o painel, se houver.
fn send_to_room(state: &AppState, msg: ClientMessage) -> Result<(), String> {
    let room = state.room.lock().map_err(|_| "estado corrompido")?;
    if room.view.code.is_none() {
        return Err("você não está em uma sala".into());
    }
    room.send(msg)
}

#[tauri::command]
fn room_set_mode(state: State<'_, AppState>, mode: ControlMode) -> Result<(), String> {
    send_to_room(&state, ClientMessage::SetMode { mode })
}

#[tauri::command]
fn room_enqueue(state: State<'_, AppState>, track: Track, next: Option<bool>) -> Result<(), String> {
    track.validate()?;
    let next = next.unwrap_or(false);
    send_to_room(&state, ClientMessage::Enqueue { track, next })
}

#[tauri::command]
fn room_remove(state: State<'_, AppState>, item_id: u64) -> Result<(), String> {
    send_to_room(&state, ClientMessage::RemoveFromQueue { item_id })
}

#[tauri::command]
fn room_vote_skip(state: State<'_, AppState>) -> Result<(), String> {
    send_to_room(&state, ClientMessage::VoteSkip)
}

#[tauri::command]
fn room_chat(state: State<'_, AppState>, text: String) -> Result<(), String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(());
    }
    if text.chars().count() > protocol::MAX_CHAT_CHARS {
        return Err(format!("mensagem com mais de {} caracteres", protocol::MAX_CHAT_CHARS));
    }
    send_to_room(&state, ClientMessage::Chat { text: text.to_owned() })
}

#[tauri::command]
fn room_play_next(state: State<'_, AppState>) -> Result<(), String> {
    send_to_room(&state, ClientMessage::PlayNext)
}

#[tauri::command]
async fn room_create(app: AppHandle, name: String) -> Result<(), String> {
    // Quem cria a sala hospeda: o servidor roda dentro deste app.
    host::ensure_running(&app).await?;
    room::connect(app.clone(), host::local_url(), ClientMessage::CreateRoom { name }).await?;
    {
        let state = app.state::<AppState>();
        let mut room = state.room.lock().map_err(|_| "estado corrompido")?;
        room.view.host_addresses = host::addresses();
    }
    room::push_view(&app);
    Ok(())
}

#[tauri::command]
async fn room_join(app: AppHandle, server: String, code: String, name: String) -> Result<(), String> {
    let url = host::server_url(&server)?;
    room::connect(app, url, ClientMessage::JoinRoom { code, name }).await
}

#[tauri::command]
fn room_leave(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    {
        let mut room = state.room.lock().map_err(|_| "estado corrompido")?;
        // Avisa o servidor; se não der, só fecha a conexão.
        if room.send(ClientMessage::LeaveRoom).is_err() {
            room.disconnect();
        }
    }
    room::push_view(&app);
    room::push_target(&app, None);
    if let Ok(discord) = state.discord.lock() {
        if let Some(d) = discord.as_ref() {
            d.set_friends(0);
        }
    }
    Ok(())
}

/// Usado pelo `bridge.js` ao carregar a página, para recuperar a sala e o alvo.
#[tauri::command]
fn room_status(state: State<'_, AppState>) -> Result<(RoomView, Option<Target>), String> {
    let room = state.room.lock().map_err(|_| "estado corrompido")?;
    Ok((room.view.clone(), room.target.clone()))
}

/// Chamado pelo `bridge.js` quando a faixa, o play/pause ou a posição mudam.
#[tauri::command]
fn player_update(
    state: NowPlaying,
    window: WebviewWindow,
    handle: AppHandle,
    app: State<'_, AppState>,
) -> Result<(), String> {
    state.validate()?;

    if let Ok(discord) = app.discord.lock() {
        if let Some(d) = discord.as_ref() {
            d.update(Some(state.clone()));
        }
    }

    let mut current = app.now_playing.lock().map_err(|_| "estado corrompido")?;
    share_with_room(&handle, &app, current.as_ref(), &state);
    let track_changed = current.as_ref().map_or(true, |c| {
        c.video_id != state.video_id || c.title != state.title || c.is_ad != state.is_ad
    });
    let play_changed = current.as_ref().map_or(true, |c| c.playing != state.playing);

    if track_changed || play_changed {
        let icon = if state.playing { "▶" } else { "⏸" };
        if state.is_ad {
            println!("[player] anúncio ({}s)", state.duration_ms / 1000);
        } else {
            println!(
                "[player] {icon} {} ({}s / {}s) id={}",
                state.label(),
                state.position_ms / 1000,
                state.duration_ms / 1000,
                state.video_id.as_deref().unwrap_or("?"),
            );
        }
        let title = if state.is_ad {
            format!("Anúncio · {APP_NAME}")
        } else {
            format!("{icon} {} · {APP_NAME}", state.label())
        };
        if let Err(e) = window.set_title(&title) {
            eprintln!("[player] não consegui mudar o título da janela: {e}");
        }
    }

    *current = Some(state);
    Ok(())
}

fn discord_client_id() -> Option<String> {
    let id = std::env::var("YTM_DISCORD_CLIENT_ID").unwrap_or_else(|_| DISCORD_CLIENT_ID.to_owned());
    let id = id.trim();
    (!id.is_empty() && id.chars().all(|c| c.is_ascii_digit())).then(|| id.to_owned())
}

fn start_discord() -> Option<Discord> {
    let Some(id) = discord_client_id() else {
        println!("[discord] desativado: YTM_DISCORD_CLIENT_ID inválido");
        return None;
    };
    match Discord::start(id) {
        Ok(d) => Some(d),
        Err(e) => {
            eprintln!("[discord] não consegui iniciar: {e}");
            None
        }
    }
}

fn main() {
    let app = tauri::Builder::default()
        .manage(AppState {
            discord: Mutex::new(start_discord()),
            ..AppState::default()
        })
        .invoke_handler(tauri::generate_handler![
            player_update,
            room_create,
            room_join,
            room_leave,
            room_status,
            room_set_mode,
            room_enqueue,
            room_remove,
            room_play_next,
            room_vote_skip,
            room_chat
        ])
        .setup(|app| {
            let url = YTM_URL.parse().expect("URL fixa válida");
            WebviewWindowBuilder::new(app, "main", WebviewUrl::External(url))
                .title(APP_NAME)
                .inner_size(1280.0, 800.0)
                .min_inner_size(800.0, 600.0)
                .initialization_script(BRIDGE_JS)
                // Os 3 primeiros são os padrões do wry; o autoplay deixa quem segue
                // o host começar a tocar sem precisar clicar na página.
                .additional_browser_args(
                    "--disable-features=msWebOOUI,msPdfOOUI,msSmartScreenProtection \
                     --autoplay-policy=no-user-gesture-required",
                )
                .build()?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("erro ao iniciar o YTM Together");

    app.run(|handle, event| {
        if let RunEvent::Exit = event {
            // Limpa o status no Discord e espera a thread terminar.
            let state = handle.state::<AppState>();
            let discord = state.discord.lock().ok().and_then(|mut d| d.take());
            drop(discord);
            if let Ok(mut room) = state.room.lock() {
                room.disconnect();
            }
            if let Ok(mut host) = state.host.lock() {
                host.stop();
            };
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn bridge_calls_registered_command() {
        assert!(super::BRIDGE_JS.contains("\"player_update\""));
    }
}
