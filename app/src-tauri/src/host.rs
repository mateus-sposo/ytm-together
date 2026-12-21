//! Servidor de salas embutido: quem cria uma sala hospeda no próprio PC, sem
//! precisar rodar outro programa. Os amigos conectam pelo IP desse PC (por
//! exemplo, o do Radmin VPN).

use std::net::{IpAddr, Ipv4Addr};

use tauri::async_runtime::JoinHandle;

pub use server::DEFAULT_PORT;

/// Servidor embutido, se este app subiu um.
#[derive(Default)]
pub struct Host {
    task: Option<JoinHandle<()>>,
}

impl Host {
    /// Para o servidor (os amigos são desconectados).
    pub fn stop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

/// Garante um servidor de salas na porta padrão deste PC.
///
/// Se a porta já está em uso, supõe que é um servidor do YTM Together já
/// rodando (outro app aberto ou o `ytm-together-server`) e usa esse.
pub async fn ensure_running(app: &tauri::AppHandle) -> Result<(), String> {
    use tauri::Manager;
    let state = app.state::<crate::AppState>();
    if state.host.lock().map_err(|_| "estado corrompido")?.task.is_some() {
        return Ok(());
    }
    match tokio::net::TcpListener::bind((Ipv4Addr::UNSPECIFIED, DEFAULT_PORT)).await {
        Ok(listener) => {
            let task = tauri::async_runtime::spawn(async move {
                if let Err(e) = server::serve(listener).await {
                    eprintln!("[host] o servidor de salas parou: {e}");
                }
            });
            let mut host = state.host.lock().map_err(|_| "estado corrompido")?;
            if host.task.is_some() {
                // Outra chamada subiu o servidor ao mesmo tempo; fica com aquele.
                task.abort();
            } else {
                host.task = Some(task);
                println!("[host] servidor de salas no ar na porta {DEFAULT_PORT}");
            }
            Ok(())
        }
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => {
            println!("[host] porta {DEFAULT_PORT} em uso: usando o servidor que já está rodando");
            Ok(())
        }
        Err(e) => Err(format!("não consegui abrir o servidor na porta {DEFAULT_PORT}: {e}")),
    }
}

/// Endereço para conectar ao servidor deste PC.
pub fn local_url() -> String {
    format!("ws://127.0.0.1:{DEFAULT_PORT}/ws")
}

/// IPs deste PC que os amigos podem usar, com o Radmin VPN primeiro.
pub fn addresses() -> Vec<String> {
    let mut found: Vec<(u8, String)> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter_map(|iface| match iface.ip() {
            IpAddr::V4(ip) if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() => {
                Some(describe(ip))
            }
            _ => None,
        })
        .collect();
    found.sort();
    found.dedup();
    found.into_iter().map(|(_, s)| s).collect()
}

/// (ordem, texto): Radmin VPN, depois rede local, depois o resto.
fn describe(ip: Ipv4Addr) -> (u8, String) {
    match ip.octets() {
        // O Radmin VPN dá endereços 26.x.x.x.
        [26, ..] => (0, format!("{ip} (Radmin VPN)")),
        _ if ip.is_private() => (1, format!("{ip} (rede local)")),
        _ => (2, ip.to_string()),
    }
}

/// Aceita o que a pessoa digitou: `26.1.2.3`, `26.1.2.3:7878` ou a URL
/// completa `ws://26.1.2.3:7878/ws`.
pub fn server_url(input: &str) -> Result<String, String> {
    let s = input.trim();
    if s.is_empty() {
        return Err("informe o endereço do host (ex.: 26.12.34.56)".into());
    }
    if s.len() > 200 {
        return Err("endereço longo demais".into());
    }
    if s.contains("://") {
        return if s.starts_with("ws://") || s.starts_with("wss://") {
            Ok(s.to_owned())
        } else {
            Err("o endereço deve ser um IP ou começar com ws://".into())
        };
    }
    let host = s.trim_end_matches('/');
    if host.contains(['/', ' ', '?', '#', '@']) {
        return Err("endereço inválido: use só o IP do host (ex.: 26.12.34.56)".into());
    }
    let has_port = host
        .rsplit_once(':')
        .is_some_and(|(_, port)| port.parse::<u16>().is_ok());
    Ok(if has_port {
        format!("ws://{host}/ws")
    } else {
        format!("ws://{host}:{DEFAULT_PORT}/ws")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_ip_ip_port_or_full_url() {
        assert_eq!(server_url(" 26.1.2.3 ").unwrap(), "ws://26.1.2.3:7878/ws");
        assert_eq!(server_url("26.1.2.3:9000").unwrap(), "ws://26.1.2.3:9000/ws");
        assert_eq!(server_url("ws://26.1.2.3:7878/ws").unwrap(), "ws://26.1.2.3:7878/ws");
        assert_eq!(server_url("meu-pc.local").unwrap(), "ws://meu-pc.local:7878/ws");
    }

    #[test]
    fn rejects_bad_addresses() {
        assert!(server_url("").is_err());
        assert!(server_url("http://26.1.2.3").is_err());
        assert!(server_url("26.1.2.3/outra/coisa").is_err());
        assert!(server_url(&"1".repeat(201)).is_err());
    }

    #[test]
    fn radmin_comes_first() {
        let mut v = vec![
            describe(Ipv4Addr::new(192, 168, 0, 10)),
            describe(Ipv4Addr::new(26, 12, 34, 56)),
        ];
        v.sort();
        assert_eq!(v[0].1, "26.12.34.56 (Radmin VPN)");
        assert_eq!(v[1].1, "192.168.0.10 (rede local)");
    }
}
