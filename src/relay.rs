//! Multistream Relay: un servidor propio (nginx-rtmp + ffmpeg) recibe la
//! emisión y la reenvía a las plataformas activadas. Se controla por SSH con
//! el comando `relay` que instala `install-relay.sh` en el servidor. También
//! puede ser un servidor ajeno: de él sólo se usan su URL y su clave RTMP.
//!
//! Las órdenes son un conjunto cerrado: nunca se pasa texto del usuario al
//! shell remoto. Los cambios valen desde el siguiente inicio de emisión.

mod ingest;

pub use ingest::RELAY_DEST_ID;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::process::{Command, Output, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

const RELAY_BIN: &str = "/usr/local/bin/relay";
/// Segundos para conectar y para dar por muerta una conexión sin respuesta
/// (`ServerAliveInterval` × `ServerAliveCountMax`).
const CONNECT_TIMEOUT_SECS: u32 = 8;
const ALIVE_INTERVAL_SECS: u32 = 5;
const ALIVE_COUNT_MAX: u32 = 2;
const MAX_ERROR_CHARS: usize = 120;
/// Plazo de una orden entera: conectado, un servidor atascado mantendría viva la
/// conexión sin responder nunca.
const COMMAND_LIMIT: Duration = Duration::from_secs(30);
const WAIT_STEP: Duration = Duration::from_millis(50);
/// La respuesta es un JSON pequeño: más que esto no se guarda.
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;

/// A qué servidor se sube la señal del relay.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum RelayTarget {
    /// El del usuario, que Escenaria controla por SSH.
    #[default]
    Own,
    /// Un servicio de multistream o cualquier otro servidor RTMP: las
    /// plataformas se activan allí.
    Other,
}

impl RelayTarget {
    pub const ALL: [Self; 2] = [Self::Own, Self::Other];

    pub fn label(self) -> &'static str {
        match self {
            Self::Own => crate::i18n::tr("Mi servidor", "My server"),
            Self::Other => crate::i18n::tr("Otros servidores", "Other servers"),
        }
    }
}

/// Servidor del relay (Ajustes → Emisión). Vacío: sin relay.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct RelayServer {
    pub host: String,
    pub user: String,
    /// Clave privada SSH (sin contraseña: la conexión no es interactiva).
    pub key_path: String,
    /// Emitir vía relay: el PC sube una sola señal al VPS en vez de una por
    /// plataforma (ver `relay::ingest`).
    pub stream_via_relay: bool,
    /// Entrada RTMP del relay (la que se ponía en OBS), p. ej. `rtmp://host/live`.
    pub ingest_url: String,
    #[serde(with = "crate::config::secret")]
    pub stream_key: String,
    /// Cuál se usa. Cada uno guarda su URL y su clave, para cambiar sin volver a pegarlas.
    pub target: RelayTarget,
    pub other_url: String,
    #[serde(with = "crate::config::secret")]
    pub other_key: String,
}

impl RelayServer {
    pub fn is_configured(&self) -> bool {
        !self.host.trim().is_empty() && !self.user.trim().is_empty() && !self.key_path.trim().is_empty()
    }

    /// `usuario@host` para ssh. Sólo caracteres de nombres de host y de
    /// usuario: un valor que empiece por `-` se leería como una opción de ssh.
    fn destination(&self) -> Result<String, RelayError> {
        let (host, user) = (self.host.trim(), self.user.trim());
        let host_ok = valid_name(host, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':' | '[' | ']'));
        let user_ok = valid_name(user, |c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
        if !host_ok || !user_ok || self.key_path.trim().is_empty() {
            return Err(RelayError::InvalidServer);
        }
        Ok(format!("{user}@{host}"))
    }
}

fn valid_name(value: &str, allowed: impl Fn(char) -> bool) -> bool {
    !value.is_empty() && !value.starts_with('-') && value.chars().all(allowed)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayPlatform {
    Twitch,
    Kick,
    YouTube,
}

impl RelayPlatform {
    pub const ALL: [Self; 3] = [Self::Twitch, Self::Kick, Self::YouTube];

    /// Nombre en `destinos.json` y en el comando `relay`.
    pub fn id(self) -> &'static str {
        match self {
            Self::Twitch => "twitch",
            Self::Kick => "kick",
            Self::YouTube => "youtube",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Twitch => "Twitch",
            Self::Kick => "Kick",
            Self::YouTube => "YouTube",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RelayCommand {
    Status,
    /// `None`: todas las plataformas.
    SetEnabled(Option<RelayPlatform>, bool),
    /// Modo prueba de Twitch (`bandwidthtest`): emite sin que nadie lo vea.
    TwitchTest(bool),
}

impl RelayCommand {
    /// Línea que se ejecuta en el servidor: la orden y después el estado en JSON.
    fn remote_line(self) -> String {
        let on_off = |on: bool| if on { "on" } else { "off" };
        let change = match self {
            Self::Status => None,
            Self::SetEnabled(platform, on) => {
                Some(format!("{RELAY_BIN} {} {}", on_off(on), platform.map_or("todas", RelayPlatform::id)))
            }
            Self::TwitchTest(on) => Some(format!("{RELAY_BIN} prueba {}", on_off(on))),
        };
        match change {
            Some(change) => format!("{change} >/dev/null && {RELAY_BIN} json"),
            None => format!("{RELAY_BIN} json"),
        }
    }
}

/// Estado de `relay json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RelayState {
    #[serde(rename = "destinos")]
    destinations: BTreeMap<String, RelayDestination>,
    /// Plataformas con un ffmpeg reenviando ahora mismo.
    #[serde(rename = "en_vivo", default)]
    live: Vec<String>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub struct RelayDestination {
    pub enabled: bool,
    #[serde(default)]
    pub test: bool,
    #[serde(default)]
    pub has_key: bool,
}

impl RelayState {
    pub fn destination(&self, platform: RelayPlatform) -> Option<RelayDestination> {
        self.destinations.get(platform.id()).copied()
    }

    pub fn is_live(&self, platform: RelayPlatform) -> bool {
        self.live.iter().any(|p| p == platform.id())
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RelayError {
    /// Host, usuario o clave vacíos o con caracteres no válidos.
    InvalidServer,
    SshMissing,
    KeyRejected,
    KeyNotFound,
    Unreachable,
    RelayMissing,
    UnexpectedResponse,
    /// Primera línea del error de ssh, recortada.
    Other(String),
}

impl std::fmt::Display for RelayError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::i18n::tr;
        let text = match self {
            Self::InvalidServer => {
                tr("Revisa el servidor, el usuario y la clave SSH.", "Check the server, user and SSH key.")
            }
            Self::SshMissing => tr("No se pudo ejecutar ssh. ¿Está instalado OpenSSH?", "Couldn't run ssh. Is OpenSSH installed?"),
            Self::KeyRejected => tr("El servidor rechazó la clave SSH.", "The server rejected the SSH key."),
            Self::KeyNotFound => tr("No se encuentra el archivo de la clave SSH.", "The SSH key file wasn't found."),
            Self::Unreachable => tr("El servidor no responde. Revisa la conexión o la IP.", "The server isn't responding. Check the connection or the IP."),
            Self::RelayMissing => tr(
                "Falta el comando «relay» en el servidor (ejecuta install-relay.sh).",
                "The “relay” command is missing on the server (run install-relay.sh).",
            ),
            Self::UnexpectedResponse => tr("Respuesta inesperada del servidor.", "Unexpected response from the server."),
            Self::Other(detail) => return f.write_str(detail),
        };
        f.write_str(text)
    }
}

impl std::error::Error for RelayError {}

/// Ejecuta la orden y devuelve el estado. Bloquea hasta que ssh termina: no
/// llamarla en el hilo de la interfaz.
pub fn run(server: &RelayServer, command: RelayCommand) -> Result<RelayState, RelayError> {
    let destination = server.destination()?;
    let mut ssh = Command::new(ssh_program());
    ssh.arg("-i")
        .arg(server.key_path.trim())
        .args(["-o", "BatchMode=yes"])
        // Sólo la clave elegida: no ofrecer al servidor las demás del agente.
        .args(["-o", "IdentitiesOnly=yes"])
        .args(["-o", &format!("ConnectTimeout={CONNECT_TIMEOUT_SECS}")])
        // La primera conexión acepta la huella del servidor; después la exige.
        .args(["-o", "StrictHostKeyChecking=accept-new"])
        .args(["-o", &format!("ServerAliveInterval={ALIVE_INTERVAL_SECS}")])
        .args(["-o", &format!("ServerAliveCountMax={ALIVE_COUNT_MAX}")])
        .arg("--")
        .arg(destination)
        .arg(command.remote_line());
    hide_console(&mut ssh);
    let output = output_within(ssh, COMMAND_LIMIT).map_err(|e| {
        log::warn!("No se pudo ejecutar ssh para el relay: {e}");
        RelayError::SshMissing
    })?;
    let Some(output) = output else {
        log::warn!("El relay no respondió en {} s", COMMAND_LIMIT.as_secs());
        return Err(RelayError::Unreachable);
    };
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        log::warn!("El relay falló ({}): {}", output.status, stderr.trim());
        return Err(classify_ssh_error(&stderr));
    }
    serde_json::from_slice(&output.stdout).map_err(|e| {
        log::warn!("Respuesta del relay no válida: {e}");
        RelayError::UnexpectedResponse
    })
}

/// Como `Command::output`, pero si no termina en `limit` lo mata y devuelve `None`.
fn output_within(mut command: Command, limit: Duration) -> std::io::Result<Option<Output>> {
    let deadline = Instant::now() + limit;
    let mut child = command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let stdout = read_in_background(child.stdout.take());
    let stderr = read_in_background(child.stderr.take());
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Ok(None);
        }
        std::thread::sleep(WAIT_STEP);
    };
    // Un proceso hijo suyo puede seguir con la salida abierta: tampoco se espera sin fin.
    let read = |pipe: Receiver<Vec<u8>>| {
        pipe.recv_timeout(deadline.saturating_duration_since(Instant::now()).max(WAIT_STEP)).ok()
    };
    Ok(read(stdout).zip(read(stderr)).map(|(stdout, stderr)| Output { status, stdout, stderr }))
}

/// Lee `pipe` hasta el final en su hilo: si se llenara, el proceso se bloquearía.
fn read_in_background(pipe: Option<impl std::io::Read + Send + 'static>) -> Receiver<Vec<u8>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        use std::io::Read as _;
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe
            && let Err(e) = pipe.take(MAX_OUTPUT_BYTES).read_to_end(&mut bytes)
        {
            log::warn!("No se pudo leer la salida de ssh: {e}");
        }
        let _ = tx.send(bytes);
    });
    rx
}

fn ssh_program() -> &'static str {
    // El de Windows, si está: el de otras herramientas (Git) puede no leer la clave igual.
    const WINDOWS_SSH: &str = r"C:\Windows\System32\OpenSSH\ssh.exe";
    if Path::new(WINDOWS_SSH).exists() { WINDOWS_SSH } else { "ssh" }
}

/// Sin ventana de consola al lanzar ssh.
fn hide_console(command: &mut Command) {
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
}

fn classify_ssh_error(stderr: &str) -> RelayError {
    // Sin la clave, ssh avisa del archivo y después también dice «Permission denied».
    if stderr.contains("Identity file") {
        RelayError::KeyNotFound
    } else if stderr.contains("Permission denied") {
        RelayError::KeyRejected
    } else if ["timed out", "Connection refused", "No route", "Could not resolve"].iter().any(|s| stderr.contains(s)) {
        RelayError::Unreachable
    } else if stderr.contains(RELAY_BIN) && ["No such file", "command not found"].iter().any(|s| stderr.contains(s)) {
        RelayError::RelayMissing
    } else {
        let first = stderr.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("ssh");
        RelayError::Other(first.chars().take(MAX_ERROR_CHARS).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server(host: &str, user: &str) -> RelayServer {
        RelayServer { host: host.into(), user: user.into(), key_path: "relay.key".into(), ..RelayServer::default() }
    }

    #[test]
    fn builds_only_known_remote_commands() {
        assert_eq!(RelayCommand::Status.remote_line(), "/usr/local/bin/relay json");
        assert_eq!(
            RelayCommand::SetEnabled(Some(RelayPlatform::Kick), false).remote_line(),
            "/usr/local/bin/relay off kick >/dev/null && /usr/local/bin/relay json"
        );
        assert_eq!(
            RelayCommand::SetEnabled(None, true).remote_line(),
            "/usr/local/bin/relay on todas >/dev/null && /usr/local/bin/relay json"
        );
        assert_eq!(
            RelayCommand::TwitchTest(true).remote_line(),
            "/usr/local/bin/relay prueba on >/dev/null && /usr/local/bin/relay json"
        );
    }

    #[test]
    fn rejects_servers_that_ssh_would_read_as_options() {
        assert_eq!(server(" relay.example.com ", "ubuntu").destination(), Ok("ubuntu@relay.example.com".into()));
        assert_eq!(server("203.0.113.7", "deploy_1").destination(), Ok("deploy_1@203.0.113.7".into()));
        assert_eq!(server("-oProxyCommand=calc", "ubuntu").destination(), Err(RelayError::InvalidServer));
        assert_eq!(server("host", "-v").destination(), Err(RelayError::InvalidServer));
        assert_eq!(server("host;rm", "ubuntu").destination(), Err(RelayError::InvalidServer));
        assert_eq!(server("", "ubuntu").destination(), Err(RelayError::InvalidServer));
        let no_key = RelayServer { key_path: " ".into(), ..server("host", "ubuntu") };
        assert!(!no_key.is_configured());
        assert_eq!(no_key.destination(), Err(RelayError::InvalidServer));
    }

    #[test]
    fn commands_end_at_their_deadline() {
        let shell = |line: &str| {
            let mut command = Command::new("cmd") ;
            command.args(["/C" , line]);
            hide_console(&mut command);
            command
        };
        let done = output_within(shell("echo listo"), Duration::from_secs(20)).unwrap().expect("termina a tiempo");
        assert!(done.status.success());
        assert_eq!(String::from_utf8_lossy(&done.stdout).trim(), "listo");

        let mut stuck = Command::new("ping") ;
        stuck.args(&["-n", "30", "127.0.0.1"][..] );
        hide_console(&mut stuck);
        let start = Instant::now();
        assert!(output_within(stuck, Duration::from_millis(300)).unwrap().is_none());
        assert!(start.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn parses_the_relay_json_state() {
        let json = r#"{"destinos":{"twitch":{"enabled":true,"test":true,"has_key":true},
            "kick":{"enabled":false,"has_key":false},"youtube":{"enabled":true,"test":false,"has_key":true}},
            "en_vivo":["youtube"]}"#;
        let state: RelayState = serde_json::from_str(json).unwrap();
        assert_eq!(
            state.destination(RelayPlatform::Twitch),
            Some(RelayDestination { enabled: true, test: true, has_key: true })
        );
        assert_eq!(state.destination(RelayPlatform::Kick), Some(RelayDestination::default()));
        assert!(state.is_live(RelayPlatform::YouTube) && !state.is_live(RelayPlatform::Twitch));
    }

    #[test]
    fn classifies_ssh_errors() {
        assert_eq!(classify_ssh_error("ubuntu@host: Permission denied (publickey)."), RelayError::KeyRejected);
        assert_eq!(classify_ssh_error("ssh: connect to host x port 22: Connection timed out"), RelayError::Unreachable);
        assert_eq!(
            classify_ssh_error("Warning: Identity file relay.key not accessible: No such file or directory.\nubuntu@host: Permission denied (publickey)."),
            RelayError::KeyNotFound
        );
        assert_eq!(classify_ssh_error("bash: /usr/local/bin/relay: command not found"), RelayError::RelayMissing);
        assert_eq!(classify_ssh_error("bash: line 1: /usr/local/bin/relay: No such file or directory"), RelayError::RelayMissing);
        assert_eq!(classify_ssh_error("\n  algo raro  \nmás"), RelayError::Other("algo raro".into()));
    }
}
