//! Servidor de salas avulso: `cargo run -p server`.
//! Escuta em 0.0.0.0:7878; troque com `YTM_SERVER_ADDR`.
//! O app também sobe este servidor sozinho quando você cria uma sala.

#[tokio::main]
async fn main() -> std::io::Result<()> {
    let addr = std::env::var("YTM_SERVER_ADDR")
        .unwrap_or_else(|_| format!("0.0.0.0:{}", server::DEFAULT_PORT));
    let listener = tokio::net::TcpListener::bind(&addr).await?;
    println!("[server] escutando em {addr}");
    println!("[server] no app, use ws://<seu-ip>:{}/ws", listener.local_addr()?.port());
    server::serve(listener).await
}
