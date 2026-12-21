fn main() {
    // Declara os comandos do app para o sistema de permissões do Tauri.
    // Sem isso, o bridge.js (que roda em music.youtube.com, uma origem remota)
    // não consegue chamá-los. Cada comando gera a permissão `allow-<nome>`.
    let manifest = tauri_build::AppManifest::new().commands(&[
        "player_update",
        "room_create",
        "room_join",
        "room_leave",
        "room_status",
        "room_set_mode",
        "room_enqueue",
        "room_remove",
        "room_play_next",
        "room_vote_skip",
        "room_chat",
    ]);
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(manifest))
        .expect("falha ao preparar o build do Tauri");
}
