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
| **Ouvir Juntos**: salas com código de convite e reprodução sincronizada (o host controla) | ✅ Fase 3 |
| Sala seguindo o algoritmo do YouTube Music do host | ✅ Fase 3 |
| Fila colaborativa (link ou "Tocar a seguir" do YouTube Music) | ✅ Fase 4 |
| Modo "todos controlam" (qualquer um troca, pausa e pula) | ✅ Fase 4 |
| Chat na sala, com som de notificação | ✅ Fase 5 |
| Votação para pular a música (maioria da sala) | ✅ Fase 5 |
| Servidor de salas embutido no app (quem cria a sala hospeda) | ✅ Fase 5 |
| Instalador para Windows | ✅ Fase 5 |
| **Discord Rich Presence** ("Ouvindo *X*") | ✅ Fase 2 |
| Discord Rich Presence nas salas ("Ouvindo *X* com 3 amigos") | ✅ Fase 3 |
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
│   ├─ host:   servidor de salas embutido (quem cria)    │             │
│   └─ discord: Rich Presence (IPC local do Discord)     │             │
└────────────────────────────────────────────────────────┼─────────────┘
                                                         ▼
                                     ┌───────── Servidor de salas ─────────┐
                                     │  Rust: axum + tokio + WebSocket     │
                                     │  salas, membros, estado, relógio    │
                                     │  (no app de quem criou a sala)      │
                                     └─────────────────────────────────────┘
```

### Ouvir Juntos

- **O áudio nunca é transmitido entre usuários.** Cada pessoa toca a música na própria conta.
  O servidor sincroniza só **estado**: ID da faixa, posição e play/pause.
- **O host controla:** o app do host envia o estado do player dele quando muda a faixa, o
  play/pause ou quando há um salto de mais de 2 s. A próxima música vem do "a seguir" do
  YouTube Music do host, então a sala ouve as recomendações do algoritmo.
- **Quem segue** recebe um "alvo" e o `bridge.js` o persegue a cada segundo: abre a faixa do
  host (recarregando a página, na mesma playlist ou mix), dá play/pause e corrige a posição se
  passar de 1,5 s de diferença.
- **Quem controla:** o host escolhe entre **Só o host** e **Todos**. No modo "Todos", qualquer
  um troca, pausa ou pula, e os outros acompanham. Quem controla só é levado ao alvo quando ele
  muda; depois disso o app não desfaz o que a pessoa faz no próprio player. Enquanto um app
  ainda está chegando ao alvo (abrindo a faixa, buscando a posição), ele não envia nada, para
  não puxar os outros de volta.
- **Fila da sala:** qualquer um adiciona músicas colando o link no painel ou usando **Tocar a
  seguir** / **Adicionar à fila** no menu do próprio YouTube Music. Quem adicionou, ou o host,
  pode tirar da fila. No fim da faixa a fila tem prioridade; com ela vazia, vale o "a seguir"
  do host.
- **Fim da faixa:** os mixes do YouTube Music são gerados por janela, então cada um teria uma
  próxima música diferente. Quem não é o host para 2 s antes do fim e espera a próxima da sala;
  o fim é medido pelo relógio da sala, não pelo último estado informado pelo player.
- **Votação para pular:** qualquer um vota, mesmo no modo "Só o host". Com a maioria (2 de 2,
  2 de 3, 3 de 4...), a sala pula: para a próxima da fila, ou, sem fila, o player do host pula
  para a próxima do "a seguir". Os votos zeram quando a música muda.
- **Chat:** as últimas 50 mensagens ficam guardadas no app, então continuam lá quando a página
  recarrega numa troca de faixa. Mensagens dos outros tocam um "plim" (🔔/🔕 no painel) e, com
  o painel fechado, aparecem no botão da sala (`👥 Sala · 2 · 💬 1`).
- **Servidor embutido:** quem cria a sala sobe o servidor dentro do próprio app, na porta 7878;
  ele fecha junto com o app. Se a porta já estiver em uso por outro servidor do YTM Together,
  o app usa esse.
- **Relógio:** os clientes medem a diferença para o relógio do servidor (`Ping`/`Pong`,
  estilo NTP, guardando a amostra de menor ida e volta).
- **Anúncios:** quem está vendo um anúncio espera ele acabar e depois pula para a posição certa.
  Durante o anúncio do host, os outros continuam na última faixa.
- **Host saiu?** O membro mais antigo vira o host. A sala some quando fica vazia.
- **Limites:** mensagens de até 16 KB (verificado antes de ler o JSON), nomes até 32
  caracteres, até 20 pessoas por sala e 200 salas por servidor. Um cliente que não acompanha
  as mensagens é desconectado, em vez de fazer a memória do servidor crescer.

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

Numa sala, o status mostra **"*Artista* · com 3 amigos"**.

## 🗂️ Estrutura

```
ytm-together/
├─ Cargo.toml            # workspace
├─ crates/
│  ├─ protocol/          # mensagens app ⇄ servidor (compartilhadas)  ✅
│  └─ server/            # servidor de salas (biblioteca + executável) ✅
└─ app/
   ├─ src-tauri/         # app Tauri 2                                ✅
   │  ├─ src/main.rs     # janela com music.youtube.com + comandos
   │  ├─ src/player.rs   # estado do player e validação dos dados
   │  ├─ src/discord.rs  # Discord Rich Presence (thread própria)
   │  ├─ src/room.rs     # cliente da sala (WebSocket) e relógio
   │  ├─ src/host.rs     # servidor de salas embutido e IPs do PC
   │  ├─ src/bridge.js   # lê/controla o player e mostra o painel da sala
   │  └─ capabilities/   # permite que music.youtube.com chame o app
   └─ ui/                # página local vazia (exigida pelo Tauri)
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
- **Discord:** IPC do Rich Presence (crate `discord-rich-presence`)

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

Gerar o instalador (`target/release/bundle/nsis/YTM Together_<versão>_x64-setup.exe`):

```powershell
cargo install tauri-cli --version "^2" --locked   # só na primeira vez
cd app/src-tauri
cargo tauri build
```

O instalador instala só para o usuário atual (sem pedir administrador) e baixa o WebView2 se o
PC não tiver. A versão instalada não abre terminal, então os logs só aparecem no `cargo run`.

### Ouvir com amigos

1. Todos precisam estar na mesma rede. O jeito mais fácil é uma VPN de jogos, como o
   **Radmin VPN**. Outra opção é liberar a porta **7878** no roteador de quem cria a sala.
2. **Quem cria a sala** clica em **👥 Sala** (canto inferior esquerdo), coloca o nome e clica em
   **Criar sala**. O servidor sobe dentro do app, e o painel mostra o código e o IP do PC
   (o do Radmin VPN aparece primeiro, `26.x.x.x`).
   - Na primeira vez, o Firewall do Windows pede permissão: marque redes **privadas e públicas**
     (o Windows às vezes trata a rede do Radmin como pública).
3. **Os amigos** colocam o IP de quem criou a sala (ex.: `26.12.34.56`), o código de 6 letras e
   o nome, e clicam em **Entrar na sala**.

A sala fica no PC de quem a criou: se esse app fechar, os amigos são desconectados.
Também dá para rodar o servidor separado (`cargo run -p server`, porta trocada com
`YTM_SERVER_ADDR`); com ele aberto, o app usa esse em vez de subir outro.

Rodar os testes:

```powershell
cargo test --workspace
```

## 🗺️ Roteiro

1. ✅ **Player:** Tauri carregando o YouTube Music, login, bridge.js lendo e controlando o player
2. 🟡 **Extras locais:** ✅ Discord Rich Presence · 🔜 teclas de mídia, bandeja
3. ✅ **Servidor de salas:** criar e entrar em sala, host controla, sincroniza faixa/play/pause/seek, segue o algoritmo do host
4. ✅ **Fila colaborativa** e modo "todos controlam": fila da sala com prioridade no fim da faixa, "Tocar a seguir" do YouTube Music vai para a fila, só o "a seguir" do host decide a próxima
5. ✅ **Polimento:** chat com som de notificação, votação para pular, servidor embutido no app, instalador para Windows, botão de voltar na tela de login do Google
6. **Próximos:** teclas de mídia e ícone na bandeja; salas pela internet sem VPN

## 📄 Aviso

Uso pessoal e entre amigos. O app não baixa, não redistribui e não bloqueia anúncios do
conteúdo: ele só exibe o site oficial do YouTube Music com funções extras por cima.
