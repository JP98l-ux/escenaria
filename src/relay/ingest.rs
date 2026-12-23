//! Emitir vía relay: en vez de una conexión por plataforma, Escenaria sube una
//! sola señal a la entrada RTMP del relay, que la reparte a Twitch, Kick y
//! YouTube. Es una cosa o la otra: con el relay activo, los destinos directos
//! de esas plataformas en el lienzo principal no se emiten (llegarían dos
//! veces). Los demás destinos (verticales, Instagram, TikTok, X,
//! personalizados) siguen saliendo directos.

use super::{RelayPlatform, RelayServer, RelayTarget};
use crate::config::{Canvas, Config, Destination, Platform};

/// Identificador reservado del destino del relay (los de usuario son aleatorios).
pub const RELAY_DEST_ID: u64 = u64::MAX;
pub const RELAY_DEST_NAME: &str = "Multistream Relay";

impl RelayPlatform {
    fn platform(self) -> Platform {
        match self {
            Self::Twitch => Platform::Twitch,
            Self::Kick => Platform::Kick,
            Self::YouTube => Platform::YouTube,
        }
    }

    /// El relay reparte a esta plataforma.
    pub fn covers(platform: Platform) -> bool {
        Self::ALL.iter().any(|p| p.platform() == platform)
    }

    /// Bitrate máximo que acepta la más estricta: el relay reenvía el mismo vídeo a todas.
    pub fn max_bitrate_kbps() -> u32 {
        Self::ALL.iter().map(|p| p.platform().max_bitrate_kbps()).min().unwrap_or(u32::MAX)
    }
}

impl RelayServer {
    /// URL y clave de entrada del servidor elegido.
    fn ingest(&self) -> (&str, &str) {
        let (url, key) = match self.target {
            RelayTarget::Own => (&self.ingest_url, &self.stream_key),
            RelayTarget::Other => (&self.other_url, &self.other_key),
        };
        (url.trim(), key.trim())
    }

    pub fn is_ingest_configured(&self) -> bool {
        let (url, key) = self.ingest();
        !url.is_empty() && !key.is_empty()
    }

    /// La URL de entrada escrita no es una URL RTMP válida (vacía no es error).
    pub fn ingest_error(&self) -> Option<String> {
        let (url, _) = self.ingest();
        if url.is_empty() {
            return None;
        }
        crate::engine::rtmp::parse_url(url).err().map(|e| format!("{e:#}"))
    }

    /// La entrada es `rtmp://` (sin TLS): la clave y el vídeo viajan sin cifrar.
    pub fn is_ingest_unencrypted(&self) -> bool {
        let scheme = self.ingest().0.split_once("://").map(|(scheme, _)| scheme);
        scheme.is_some_and(|s| s.eq_ignore_ascii_case("rtmp"))
    }

    /// Destino RTMP del relay, en el lienzo principal.
    pub fn ingest_destination(&self) -> Destination {
        let (url, key) = self.ingest();
        Destination {
            id: RELAY_DEST_ID,
            name: RELAY_DEST_NAME.into(),
            enabled: true,
            server: url.into(),
            key: key.into(),
            canvas: Canvas::Main,
            ..Destination::new(Platform::Custom)
        }
    }
}

impl Config {
    /// Destino directo que no se emite porque lo cubre el relay.
    pub fn routed_by_relay(&self, dest: &Destination) -> bool {
        self.relay.stream_via_relay
            && dest.id != RELAY_DEST_ID
            && RelayPlatform::covers(dest.platform)
            && self.dest_canvas(dest) == Canvas::Main
    }

    /// Lo que se emite al iniciar: los destinos activos y configurados que no
    /// cubre el relay, más el relay si se emite por él.
    pub fn stream_destinations(&self) -> Vec<Destination> {
        let mut dests: Vec<Destination> = self
            .destinations
            .iter()
            .filter(|d| d.enabled && d.is_configured() && !self.routed_by_relay(d))
            .cloned()
            .collect();
        if self.relay.stream_via_relay && self.relay.is_ingest_configured() {
            dests.push(self.relay.ingest_destination());
        }
        dests
    }

    /// Bitrate máximo de un destino que se emite.
    pub fn dest_max_bitrate_kbps(&self, dest: &Destination) -> u32 {
        if dest.id == RELAY_DEST_ID { RelayPlatform::max_bitrate_kbps() } else { dest.platform.max_bitrate_kbps() }
    }

    /// Nombre de un destino que se emite (también el del relay).
    pub fn stream_dest_name(&self, id: u64) -> Option<&str> {
        if id == RELAY_DEST_ID {
            return Some(RELAY_DEST_NAME);
        }
        self.destinations.iter().find(|d| d.id == id).map(|d| d.name.as_str())
    }

    /// Problema que impide emitir vía relay, para avisar antes de empezar.
    pub fn relay_problem(&self) -> Option<String> {
        if !self.relay.stream_via_relay {
            return None;
        }
        if !self.relay.is_ingest_configured() {
            return Some(String::from(crate::i18n::tr(
                "Multistream Relay: falta la URL de entrada o la clave (Ajustes → Emisión).",
                "Multistream Relay: ingest URL or stream key missing (Settings → Stream).",
            )));
        }
        if let Some(error) = self.relay.ingest_error() {
            return Some(format!("Multistream Relay: {error}"));
        }
        // Twitch y Kick no aceptan HEVC y el relay les reenvía el mismo vídeo.
        if self.output.encoder.is_hevc() {
            return Some(String::from(crate::i18n::tr(
                "Multistream Relay reenvía a Twitch y Kick, que no admiten HEVC: elige H.264 en Ajustes → Salida.",
                "Multistream Relay forwards to Twitch and Kick, which don't support HEVC: choose H.264 in Settings → Output.",
            )));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dest(platform: Platform) -> Destination {
        Destination { enabled: true, server: "rtmp://example.invalid/app".into(), key: "k".into(), ..Destination::new(platform) }
    }

    fn config_with_relay(via_relay: bool) -> Config {
        let relay = RelayServer {
            stream_via_relay: via_relay,
            ingest_url: " rtmp://relay.example.invalid/live ".into(),
            stream_key: "secreta".into(),
            ..RelayServer::default()
        };
        let destinations = vec![dest(Platform::Twitch), dest(Platform::Kick), dest(Platform::YouTube), dest(Platform::X)];
        Config { destinations, relay, ..Config::default() }
    }

    fn platforms(dests: &[Destination]) -> Vec<(Platform, u64)> {
        dests.iter().map(|d| (d.platform, d.id)).collect()
    }

    #[test]
    fn without_relay_every_active_destination_streams_directly() {
        let config = config_with_relay(false);
        let dests = config.stream_destinations();
        assert_eq!(dests.len(), 4);
        assert!(dests.iter().all(|d| d.id != RELAY_DEST_ID && !config.routed_by_relay(d)));
        assert_eq!(config.relay_problem(), None);
    }

    #[test]
    fn via_relay_replaces_twitch_kick_and_youtube_with_one_connection() {
        let config = config_with_relay(true);
        let dests = config.stream_destinations();
        let got = platforms(&dests);
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].0, Platform::X);
        assert_eq!(got[1], (Platform::Custom, RELAY_DEST_ID));
        let relay = &dests[1];
        assert_eq!(relay.server, "rtmp://relay.example.invalid/live");
        assert!(!relay.uses_enhanced(&config) && relay.canvas == Canvas::Main);
        assert_eq!(config.dest_max_bitrate_kbps(relay), RelayPlatform::max_bitrate_kbps());
        assert_eq!(config.stream_dest_name(RELAY_DEST_ID), Some(RELAY_DEST_NAME));
    }

    #[test]
    fn vertical_destinations_keep_streaming_directly() {
        let mut config = config_with_relay(true);
        config.vertical.enabled = true;
        config.destinations[2].canvas = Canvas::Vertical;
        let youtube_vertical = &config.destinations[2];
        assert!(!config.routed_by_relay(youtube_vertical));
        assert!(config.stream_destinations().iter().any(|d| d.id == youtube_vertical.id));
    }

    #[test]
    fn relay_without_ingest_is_reported() {
        let mut config = config_with_relay(true);
        config.relay.stream_key = "  ".into();
        assert!(config.relay_problem().is_some());
        assert!(config.stream_destinations().iter().all(|d| d.id != RELAY_DEST_ID));
        config.relay.stream_key = "k".into();
        assert_eq!(config.relay_problem(), None);
        config.relay.ingest_url = "http://relay.example.invalid/live".into();
        assert!(config.relay.ingest_error().is_some() && config.relay_problem().is_some());
        config.relay.ingest_url = String::new();
        assert_eq!(config.relay.ingest_error(), None, "vacía no es un error de formato");
    }

    #[test]
    fn each_relay_server_keeps_its_own_url_and_key() {
        let mut config = config_with_relay(true);
        config.relay.target = RelayTarget::Other;
        assert!(config.relay_problem().is_some(), "el otro servidor aún no tiene datos");
        assert!(config.stream_destinations().iter().all(|d| d.id != RELAY_DEST_ID), "no se emite al propio por error");

        // Hay servicios cuya URL no lleva nada detrás del dominio.
        config.relay.other_url = "rtmp://multi.example.invalid".into();
        config.relay.other_key = " otra ".into();
        assert_eq!(config.relay_problem(), None);
        let relay = config.relay.ingest_destination();
        assert_eq!((relay.server.as_str(), relay.key.as_str()), ("rtmp://multi.example.invalid", "otra"));
        assert_eq!(platforms(&config.stream_destinations()).len(), 2, "Twitch, Kick y YouTube no salen también directos");

        config.relay.target = RelayTarget::Own;
        let relay = config.relay.ingest_destination();
        assert_eq!((relay.server.as_str(), relay.key.as_str()), ("rtmp://relay.example.invalid/live", "secreta"));
    }

    #[test]
    fn a_config_from_before_the_selector_keeps_the_own_server() {
        let old = r#"{"host":"h","user":"u","key_path":"k","stream_via_relay":true,"ingest_url":"rtmp://h/live"}"#;
        let relay: RelayServer = serde_json::from_str(old).unwrap();
        assert_eq!(relay.target, RelayTarget::Own);
        assert_eq!(relay.ingest().0, "rtmp://h/live");
    }

    #[test]
    fn relay_bitrate_cap_is_the_strictest_platform() {
        let strictest = [Platform::Twitch, Platform::Kick, Platform::YouTube].map(Platform::max_bitrate_kbps);
        assert_eq!(RelayPlatform::max_bitrate_kbps(), strictest.into_iter().min().unwrap());
    }
}

#[cfg(test)]
#[test]
fn relay_stream_key_is_never_saved_in_plain_text() {
    let relay = RelayServer {
        stream_key: "live_clave_secreta".into(),
        other_key: "live_otra_secreta".into(),
        ..RelayServer::default()
    };
    let json = serde_json::to_string(&relay).unwrap();
    assert!(!json.contains("live_clave_secreta") && !json.contains("live_otra_secreta"), "{json}");
    let back: RelayServer = serde_json::from_str(&json).unwrap();
    assert_eq!(back, relay);
}
