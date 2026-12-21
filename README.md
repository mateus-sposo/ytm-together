# YTM Together 🎧

Cliente desktop para o **YouTube Music**, feito em **Rust** com **Tauri 2**, com funções extras:
**ouvir música junto com amigos** em salas sincronizadas e **Discord Rich Presence**.

> ⚠️ Projeto pessoal, sem fins comerciais, feito para uso entre amigos.
> Não é afiliado ao YouTube nem ao Google. Cada pessoa usa a **própria conta** do YouTube Music.

---

## ✨ Funções

| Função | Status |
|---|---|
| Tocar o YouTube Music completo (login, playlists, Premium, recomendações) | ✅ Fase 1 |
| Ler o player no Rust (faixa, artista, posição, play/pause, anúncios) | ✅ Fase 1 |
| **Ouvir Juntos**: salas com código de convite e reprodução sincronizada | 🔜 Planejado |
| Fila colaborativa ou fila pelo algoritmo do YouTube Music | 🔜 Planejado |
| Chat e reações na sala | 🔜 Planejado |
| **Discord Rich Presence** ("Ouvindo *X*") | ✅ Fase 2 |
| Discord Rich Presence nas salas ("Ouvindo *X* com 3 amigos") | 🔜 Planejado |
| Teclas de mídia, atalhos globais e ícone na bandeja | 🔜 Planejado |

## 🧭 Como funciona

O app **envolve o site oficial** (`music.youtube.com`) numa webview do Tauri. Um script injetado
lê e controla o player (faixa atual, play/pause, posição) e conversa com o backend em Rust.
Assim, tudo o que o site oferece funciona sem depender de APIs não oficiais.

```
┌──────────────────────── App desktop (Tauri 2) ───────────────────────┐
│  Webview: music.youtube.com  ◄──►  Script injetado (bridge.js)       │
│                                        │  comandos / eventos Tauri   │
│  Backend Rust ◄────────────────────────┘                             │
│   ├─ player: estado da faixa atual                                   │
│   ├─ room:   cliente WebSocket da sala  ───────────────┐             │
│   └─ discord: Rich Presence (IPC local do Discord)     │             │
└────────────────────────────────────────────────────────┼─────────────┘
                                                         ▼
                                     ┌───────── Servidor de salas ─────────┐
                                     │  Rust: axum + tokio + WebSocket     │
                                     │  salas, membros, fila, chat, relógio│
                                     └─────────────────────────────────────┘
```

### Ouvir Juntos

- **O áudio nunca é transmitido entre usuários.** Cada pessoa toca a música na própria conta.
  O servidor sincroniza só **estado**: ID da faixa, posição, play/pause, fila.
- **Relógio:** os clientes medem a diferença para o relógio do servidor (`Ping`/`Pong`,
  estilo NTP) e calculam a posição atual a partir de `position_ms` + tempo decorrido.
- **Correção de deriva:** se um cliente sair mais de ~500 ms da posição esperada, o app pula para a posição certa.
- **Anúncios e carregamento:** antes de iniciar uma faixa, a sala espera o `Ready` de todos
  (ou um tempo-limite), já que quem não tem Premium pode ver anúncios.
- **Modos de fila:** `manual` (membros adicionam) ou `algorithm` (o app do host repassa o
  "a seguir" do YouTube Music para a sala).
- **Limites:** toda mensagem tem tamanho máximo (`MAX_MESSAGE_BYTES`), verificado antes de
  interpretar o JSON. Mensagens grandes demais são recusadas com erro, nunca cortadas.

O formato das mensagens está em [`crates/protocol`](crates/protocol/src/lib.rs).

### Discord Rich Presence

O backend conversa com o cliente do Discord aberto no PC (IPC local, `src/discord.rs`) e mostra
**"Ouvindo *Música*"**, com o artista, a capa, a barra de tempo e um botão
**"Ouvir no YouTube Music"**. Pausado, mostra "⏸ Pausado"; durante anúncios, o status some.

- A conexão roda numa thread própria que guarda só o estado mais recente do player: um
  Discord fechado ou lento nunca trava o app, e a memória usada não cresce.
- Com o Discord fechado, o app tenta conectar de novo a cada 15 s.
- O Discord limita a frequência de atualizações, então o status só é reenviado quando muda a
  faixa, o play/pause ou quando há um salto de mais de 2 s na posição.
- O ID do aplicativo no Discord fica em `DISCORD_CLIENT_ID` (`main.rs`) e pode ser trocado
  com a variável de ambiente `YTM_DISCORD_CLIENT_ID`.

Nas salas (fase 3), o status vai mostrar **"Ouvindo *Música* com 3 amigos"**.

## 🗂️ Estrutura

```
ytm-together/
├─ Cargo.toml            # workspace
├─ crates/
│  ├─ protocol/          # mensagens app ⇄ servidor (compartilhadas)  ✅
│  └─ server/            # servidor de salas (axum + WebSocket)       🔜
└─ app/
   ├─ src-tauri/         # app Tauri 2                                ✅
   │  ├─ src/main.rs     # janela com music.youtube.com + comandos
   │  ├─ src/player.rs   # estado do player e validação dos dados
   │  ├─ src/discord.rs  # Discord Rich Presence (thread própria)
   │  ├─ src/bridge.js   # script injetado que lê e controla o player
   │  └─ capabilities/   # permite que music.youtube.com chame o app
   └─ ui/                # painéis próprios (sala, chat)              🔜
```

### Segurança da ponte

O `bridge.js` roda dentro de `music.youtube.com`, que para o Tauri é uma origem **remota**.
Por isso:

- só os comandos listados em `build.rs` (`AppManifest`) existem para a página, e só os que
  a capability `youtube-music` libera podem ser chamados;
- todo dado vindo da página é validado no Rust (`NowPlaying::validate`): textos acima de
  300 caracteres e IDs com caracteres inesperados são recusados com erro.

## 🛠️ Stack

- **App:** [Tauri 2](https://tauri.app) (Rust + webview do sistema, WebView2 no Windows)
- **Servidor:** [axum](https://github.com/tokio-rs/axum), [tokio](https://tokio.rs), WebSocket
- **Protocolo:** `serde` + JSON
- **Discord:** IPC do Rich Presence (ex.: crate `discord-rich-presence`)

## 🚀 Como rodar (desenvolvimento)

Pré-requisitos no Windows:

1. [Rust](https://rustup.rs) (toolchain MSVC) e Visual Studio Build Tools (C++)
2. WebView2 (já vem no Windows 11)

Rodar o app (a primeira compilação demora alguns minutos):

```powershell
cargo run -p ytm-together
```

O terminal mostra o que o app lê do player, por exemplo:

```
[player] ▶ Sunflower — Post Malone e Swae Lee (0s / 161s) id=ApXoWvfEYVU
```

Rodar os testes:

```powershell
cargo test --workspace
```

## 🗺️ Roteiro

1. ✅ **Player:** Tauri carregando o YouTube Music, login, bridge.js lendo e controlando o player
2. 🟡 **Extras locais:** ✅ Discord Rich Presence · 🔜 teclas de mídia, bandeja
3. **Servidor de salas:** criar e entrar em sala, sincronizar play/pause/seek entre dois clientes
4. **Fila colaborativa** e modo algoritmo
5. **Polimento:** chat, votação para pular, tratamento de anúncios e regiões, instalador

## 📄 Aviso

Uso pessoal e entre amigos. O app não baixa, não redistribui e não bloqueia anúncios do
conteúdo: ele só exibe o site oficial do YouTube Music com funções extras por cima.
