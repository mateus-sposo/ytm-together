//! Estado do player do YouTube Music, recebido do `bridge.js`.

use serde::{Deserialize, Serialize};

/// Limite de cada texto vindo da página. Um valor maior é recusado, não cortado.
pub const MAX_TEXT_CHARS: usize = 300;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NowPlaying {
    pub video_id: Option<String>,
    /// Um anúncio está tocando no lugar da música (conta sem Premium).
    #[serde(default)]
    pub is_ad: bool,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub artwork_url: Option<String>,
    pub playing: bool,
    pub position_ms: u64,
    pub duration_ms: u64,
    /// Playlist ou mix em que a faixa está tocando (`list=` do endereço).
    #[serde(default)]
    pub list_id: Option<String>,
}

impl NowPlaying {
    /// Confere os dados vindos da página antes de usá-los.
    pub fn validate(&self) -> Result<(), String> {
        let texts = [
            ("title", Some(self.title.as_str())),
            ("artist", Some(self.artist.as_str())),
            ("album", Some(self.album.as_str())),
            ("artwork_url", self.artwork_url.as_deref()),
            ("video_id", self.video_id.as_deref()),
        ];
        for (field, value) in texts {
            if let Some(v) = value {
                if v.chars().count() > MAX_TEXT_CHARS {
                    return Err(format!("{field} passa de {MAX_TEXT_CHARS} caracteres"));
                }
            }
        }
        if let Some(id) = &self.video_id {
            let ok = !id.is_empty() && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
            if !ok {
                return Err(format!("video_id inválido: {id:?}"));
            }
        }
        if let Some(list) = &self.list_id {
            if !protocol::is_valid_youtube_id(list, 64) {
                return Err(format!("list_id inválido: {list:?}"));
            }
        }
        if self.title.trim().is_empty() {
            return Err("title vazio".into());
        }
        Ok(())
    }

    /// Texto curto para o título da janela (e, mais tarde, para o Discord).
    pub fn label(&self) -> String {
        if self.artist.is_empty() {
            self.title.clone()
        } else {
            format!("{} — {}", self.title, self.artist)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> NowPlaying {
        NowPlaying {
            video_id: Some("dQw4w9WgXcQ".into()),
            is_ad: false,
            title: "Never Gonna Give You Up".into(),
            artist: "Rick Astley".into(),
            album: String::new(),
            artwork_url: None,
            playing: true,
            position_ms: 1_000,
            duration_ms: 213_000,
            list_id: None,
        }
    }

    #[test]
    fn accepts_valid_state() {
        assert!(sample().validate().is_ok());
        assert_eq!(sample().label(), "Never Gonna Give You Up — Rick Astley");
    }

    #[test]
    fn rejects_text_over_limit() {
        let mut s = sample();
        s.title = "á".repeat(MAX_TEXT_CHARS + 1);
        assert!(s.validate().is_err());
        s.title = "á".repeat(MAX_TEXT_CHARS);
        assert!(s.validate().is_ok());
    }

    #[test]
    fn rejects_bad_video_id() {
        let mut s = sample();
        s.video_id = Some("abc\"<script>".into());
        assert!(s.validate().is_err());
    }
}
