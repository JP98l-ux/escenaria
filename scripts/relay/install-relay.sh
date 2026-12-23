#!/usr/bin/env bash
# install-relay.sh — Prepara un servidor Debian/Ubuntu como relay de multistream (OBS o Escenaria).
#
# Qué hace:
#   1. Instala nginx con su módulo RTMP, ffmpeg y jq.
#   2. Crea /opt/relay/destinos.json. Si nginx ya tenía un bloque rtmp con una
#      aplicación «live-…», conserva la aplicación y las claves que encuentre.
#   3. Crea /opt/relay/relay.sh: nginx lo ejecuta al iniciar el stream y lanza un
#      ffmpeg por plataforma activada (con reintento automático si una se cae).
#   4. Crea el comando `relay` para elegir plataformas y guardar sus claves. La
#      app lo usa por SSH.
#   5. Escribe el bloque rtmp de nginx (con respaldo y verificación) y deja nginx
#      en un solo proceso, para que ninguna plataforma se quede sin video.
#   6. Abre el puerto 1935 en el cortafuegos interno (iptables) si está bloqueado.
#
# Uso:  bash install-relay.sh   (con un usuario que pueda usar sudo, o como root)
# Se puede repetir: no sobrescribe destinos.json ni la clave de entrada.
# Guía: docs/RELAY-ORACLE.md (español) y docs/RELAY.md (inglés)
# Licencia: GPL-3.0 (parte de Escenaria, basado en Midulive de midudev).

set -euo pipefail

# --- Rutas (se pueden cambiar con variables de entorno para pruebas) ---------
NGINX_CONF="${NGINX_CONF:-/etc/nginx/nginx.conf}"
RELAY_DIR="${RELAY_DIR:-/opt/relay}"
LOG_DIR="${LOG_DIR:-/var/log/relay}"
BIN_DIR="${BIN_DIR:-/usr/local/bin}"
TEST_MODE="${TEST_MODE:-0}"          # 1 = no usa sudo/apt/systemctl (solo para pruebas)
OWNER="${OWNER:-${SUDO_USER:-$(id -un)}}"   # usuario con el que la app entra por SSH

if [ "$TEST_MODE" = "1" ] || [ "$(id -u)" = "0" ]; then SUDO=""; else SUDO="sudo"; fi

say()  { printf '\033[1;32m==>\033[0m %s\n' "$*"; }
warn() { printf '\033[1;33m!!\033[0m %s\n' "$*"; }
die()  { printf '\033[1;31mERROR:\033[0m %s\n' "$*" >&2; exit 1; }

# --- 1. Dependencias ----------------------------------------------------------
if [ "$TEST_MODE" != "1" ]; then
  command -v apt-get >/dev/null 2>&1 || die "Este instalador es para Debian o Ubuntu (necesita apt-get)."
  say "Instalando nginx, el módulo RTMP, ffmpeg y jq..."
  $SUDO apt-get update -qq
  $SUDO env DEBIAN_FRONTEND=noninteractive apt-get install -y nginx libnginx-mod-rtmp ffmpeg jq procps openssl >/dev/null
fi
command -v jq >/dev/null 2>&1 || die "jq no está instalado"
[ -f "$NGINX_CONF" ] || die "No encuentro $NGINX_CONF"

# Usuario con el que corre nginx (por defecto www-data)
NGINX_USER="$(grep -oP '^\s*user\s+\K[^;\s]+' "$NGINX_CONF" 2>/dev/null | head -1 || true)"
NGINX_USER="${NGINX_USER:-www-data}"

# --- 2. Leer configuración actual --------------------------------------------
CONF_TXT="$($SUDO cat "$NGINX_CONF")"

APP="$(grep -oP 'application\s+\Klive-[A-Za-z0-9_-]+' <<<"$CONF_TXT" | head -1 || true)"
NEW_INSTALL=false
if [ -z "$APP" ]; then
  # Un bloque rtmp ajeno se borraría más abajo: mejor no tocarlo.
  if grep -qE '^\s*rtmp\s*\{' <<<"$CONF_TXT"; then
    die "$NGINX_CONF ya tiene un bloque rtmp que no es de este relay. Quítalo o usa otro servidor."
  fi
  NEW_INSTALL=true
  APP="live-$(openssl rand -hex 8)"
# El bloque rtmp se reemplaza desde su línea hasta el final del archivo.
elif ! grep -qE '^rtmp \{' <<<"$CONF_TXT"; then
  die "El bloque rtmp de $NGINX_CONF no empieza por 'rtmp {' al principio de la línea."
elif sed '1,/^rtmp {/d' <<<"$CONF_TXT" | grep -qE '^(http|stream|mail|events)\b'; then
  die "En $NGINX_CONF hay otros bloques después de 'rtmp {'. Mueve el bloque rtmp al final."
fi

TW_KEY="$(grep -oP 'live\.twitch\.tv/app/\K[^?;\s]+' <<<"$CONF_TXT" | head -1 || true)"
if grep -q 'bandwidthtest=true' <<<"$CONF_TXT"; then TW_TEST=true; else TW_TEST=false; fi

KICK_FULL="$(grep -oP 'flv\s+\Krtmps://[^;\s]+' <<<"$CONF_TXT" | head -1 || true)"
if [ -n "$KICK_FULL" ]; then
  KICK_URL="${KICK_FULL%/*}/"
  KICK_KEY="${KICK_FULL##*/}"
else
  KICK_URL="rtmps://fa723fc1b171.global-contribute.live-video.net:443/app/"
  KICK_KEY=""
fi

YT_KEY="$(grep -oP 'youtube\.com/live2/\K[^;\s]+' <<<"$CONF_TXT" | head -1 || true)"

en() { [ -n "$1" ] && echo true || echo false; }

say "Claves encontradas -> Twitch: ${#TW_KEY} car. | Kick: ${#KICK_KEY} car. | YouTube: ${#YT_KEY} car."

# --- 3. destinos.json ---------------------------------------------------------
$SUDO mkdir -p "$RELAY_DIR"
DEST_JSON="$RELAY_DIR/destinos.json"

if $SUDO test -f "$DEST_JSON"; then
  warn "$DEST_JSON ya existe: lo conservo tal cual."
else
  say "Creando $DEST_JSON"
  $SUDO install -m 600 /dev/null "$DEST_JSON"   # nunca legible por otros: lleva las claves
  jq -n \
    --arg tw "$TW_KEY" --argjson twt "$TW_TEST" --argjson twe "$(en "$TW_KEY")" \
    --arg ku "$KICK_URL" --arg kk "$KICK_KEY" --argjson ke "$(en "$KICK_KEY")" \
    --arg yk "$YT_KEY" --argjson ye "$(en "$YT_KEY")" \
    '{
      twitch:  {enabled: $twe, test: $twt, url: "rtmp://live.twitch.tv/app/",       key: $tw},
      kick:    {enabled: $ke,              url: $ku,                               key: $kk},
      youtube: {enabled: $ye,              url: "rtmp://a.rtmp.youtube.com/live2/", key: $yk}
    }' | $SUDO tee "$DEST_JSON" >/dev/null
fi

# Clave de entrada: la que se escribe en Escenaria. Sin ella no se reenvía nada.
INGEST_KEY_FILE="$RELAY_DIR/clave-entrada"
if $SUDO test -s "$INGEST_KEY_FILE"; then
  warn "Conservo la clave de entrada que ya había."
elif [ "$NEW_INSTALL" = true ]; then
  $SUDO install -m 600 /dev/null "$INGEST_KEY_FILE"
  openssl rand -hex 16 | $SUDO tee "$INGEST_KEY_FILE" >/dev/null
else
  warn "Tu relay acepta cualquier clave de emisión. Para exigir la tuya: relay entrada"
  $SUDO install -m 600 /dev/null "$INGEST_KEY_FILE"
fi

# --- 4. relay.sh (lo ejecuta nginx) -------------------------------------------
say "Creando $RELAY_DIR/relay.sh"
$SUDO tee "$RELAY_DIR/relay.sh" >/dev/null <<'RELAY_SH'
#!/usr/bin/env bash
# Lo ejecuta nginx-rtmp al empezar una transmisión:  relay.sh <app> <name>
# Lanza un ffmpeg (copia sin recodificar) por cada plataforma activada en destinos.json.
# Si un destino se cae, lo reintenta cada 3 s sin afectar a los demás.

APP="$1"; NAME="$2"
RELAY_DIR="${RELAY_DIR:-/opt/relay}"
LOG_DIR="${LOG_DIR:-/var/log/relay}"
CONF="$RELAY_DIR/destinos.json"
SRC="rtmp://127.0.0.1/$APP/$NAME"

mkdir -p "$LOG_DIR" 2>/dev/null

# Archivo vacío: relay anterior a la clave de entrada, que acepta cualquiera. Si
# no se puede leer, no se reenvía.
expected="$(cat "$RELAY_DIR/clave-entrada")" || exit 1
if [ -n "$expected" ] && [ "$NAME" != "$expected" ]; then
  echo "$(date '+%F %T') clave de entrada incorrecta: no se reenvía" >> "$LOG_DIR/entrada.log"
  exit 1
fi

pids=()

cleanup() {
  for p in "${pids[@]}"; do
    kill  -TERM "$p"    2>/dev/null   # bucle de reintento (primero, para que no relance)
    pkill -TERM -P "$p" 2>/dev/null   # ffmpeg hijo
  done
  exit 0
}
trap cleanup TERM INT HUP

for plat in $(jq -r 'to_entries[] | select(.value.enabled == true and (.value.key // "") != "") | .key' "$CONF"); do
  url="$(jq -r --arg p "$plat" '.[$p].url' "$CONF")"
  key="$(jq -r --arg p "$plat" '.[$p].key' "$CONF")"
  extra="$(jq -r --arg p "$plat" 'if .[$p].test == true then "?bandwidthtest=true" else "" end' "$CONF")"
  dest="${url%/}/${key}${extra}"
  log="$LOG_DIR/$plat.log"
  (
    while true; do
      echo "$(date '+%F %T') ▶ conectando a $plat" >> "$log"
      /usr/bin/ffmpeg -nostdin -loglevel warning -i "$SRC" -c copy -f flv "$dest" 2>> "$log"
      rc=$?
      echo "$(date '+%F %T') ■ ffmpeg de $plat terminó (código $rc), reintento en 3 s" >> "$log"
      sleep 3
    done
  ) &
  pids+=("$!")
done

wait
RELAY_SH
$SUDO chmod 755 "$RELAY_DIR/relay.sh"

# --- 5. Comando `relay` -------------------------------------------------------
say "Creando comando $BIN_DIR/relay"
$SUDO mkdir -p "$BIN_DIR"
$SUDO tee "$BIN_DIR/relay" >/dev/null <<'RELAY_CLI'
#!/usr/bin/env bash
# relay — controla a qué plataformas sale el stream.
CONF="${RELAY_CONF:-/opt/relay/destinos.json}"
INGEST_KEY_FILE="$(dirname "$CONF")/clave-entrada"
LOG_DIR="${LOG_DIR:-/var/log/relay}"
PLATS="twitch kick youtube"

mask() { sed -E 's#(app/|live2/)[^ ?"]+#\1***#g; s#(sk_)[A-Za-z0-9_-]+#\1***#g; s#(live_)[A-Za-z0-9_]+#\1***#g'; }

save() {  # escribe conservando dueño y permisos del archivo
  local tmp; tmp="$(mktemp)"
  if jq "$@" "$CONF" > "$tmp"; then cat "$tmp" > "$CONF"; rm -f "$tmp"; else rm -f "$tmp"; exit 1; fi
}

check_plat() {
  jq -e --arg p "$1" 'has($p)' "$CONF" >/dev/null || { echo "Plataforma desconocida: $1 (usa: $PLATS)"; exit 1; }
}

en_vivo() {  # plataformas con ffmpeg corriendo ahora
  pgrep -a -x ffmpeg 2>/dev/null | grep -- '-f flv' | grep -oE 'twitch\.tv|live-video\.net|youtube\.com' \
    | sed 's/twitch\.tv/twitch/; s/live-video\.net/kick/; s/youtube\.com/youtube/' | sort -u
}

case "${1:-estado}" in
  estado)
    echo "Destinos configurados:"
    jq -r 'to_entries[] | "  \(.key | ascii_upcase | .[0:1])\(.key[1:]): \(if .value.enabled then "ACTIVO" else "apagado" end)\(if .value.test then "  (modo prueba)" else "" end)\(if (.value.key // "") == "" then "  [sin clave]" else "" end)"' "$CONF"
    echo "Transmitiendo ahora:"
    live="$(en_vivo)"; if [ -n "$live" ]; then echo "$live" | sed 's/^/  ● /'; else echo "  (nada)"; fi
    ;;
  on|off)
    [ -n "${2:-}" ] || { echo "Uso: relay $1 <$(echo $PLATS | tr ' ' '|')|todas>"; exit 1; }
    v=$([ "$1" = on ] && echo true || echo false)
    if [ "$2" = todas ]; then
      save --argjson v "$v" 'map_values(.enabled = $v)'
    else
      check_plat "$2"; save --arg p "$2" --argjson v "$v" '.[$p].enabled = $v'
    fi
    echo "OK: $2 -> $1  (se aplica en el siguiente 'Iniciar transmisión')"
    ;;
  solo)
    [ -n "${2:-}" ] || { echo "Uso: relay solo <plataforma> [plataforma...]"; exit 1; }
    shift; for p in "$@"; do check_plat "$p"; done
    save --arg list "$*" '($list | split(" ")) as $on | reduce keys[] as $k (.; .[$k].enabled = ($on | index([$k]) != null))'
    echo "OK: solo $* activadas"
    ;;
  prueba)
    case "${2:-}" in on) v=true;; off) v=false;; *) echo "Uso: relay prueba on|off  (modo oculto de Twitch)"; exit 1;; esac
    save --argjson v "$v" '.twitch.test = $v'
    echo "OK: modo prueba de Twitch -> ${2}"
    ;;
  clave)
    [ -n "${2:-}" ] || { echo "Uso: relay clave <plataforma>"; exit 1; }
    check_plat "$2"
    if [ -n "${RELAY_KEY:-}" ]; then k="$RELAY_KEY"; else read -rsp "Pega la clave de $2 (una sola vez) y Enter: " k; echo; fi
    k="$(printf '%s' "$k" | tr -d '\r\n ')"
    [ -n "$k" ] || { echo "Clave vacía, no cambié nada"; exit 1; }
    save --arg p "$2" --arg k "$k" '.[$p].key = $k'
    echo "OK: clave de $2 guardada (${#k} caracteres)"
    ;;
  entrada)   # clave que debe usar Escenaria para que el relay reenvíe
    read -rsp "Clave de entrada nueva (letras, números, - y _) y Enter: " k; echo
    [[ "$k" =~ ^[A-Za-z0-9_-]{16,}$ ]] || { echo "Usa al menos 16 letras, números, - o _. No cambié nada"; exit 1; }
    printf '%s\n' "$k" > "$INGEST_KEY_FILE" || exit 1
    echo "OK: escribe la misma clave en OBS o en Escenaria"
    ;;
  url)
    [ -n "${2:-}" ] && [ -n "${3:-}" ] || { echo "Uso: relay url <plataforma> <rtmp(s)://servidor/app/>"; exit 1; }
    check_plat "$2"; save --arg p "$2" --arg u "$3" '.[$p].url = $u'
    echo "OK: URL de $2 actualizada"
    ;;
  json)   # estado legible por máquinas (para la app), sin claves
    jq --argjson live "$(en_vivo | jq -R . | jq -s .)" \
      'map_values({enabled, test: (.test // false), has_key: ((.key // "") != ""), url}) | {destinos: ., en_vivo: $live}' "$CONF"
    ;;
  logs)
    p="${2:-}"
    if [ -n "$p" ]; then tail -n "${3:-20}" "$LOG_DIR/$p.log" 2>/dev/null | mask || echo "Sin log para $p"
    else for f in "$LOG_DIR"/*.log; do [ -f "$f" ] || continue; echo "== $(basename "$f" .log)"; tail -n 5 "$f" | mask; done; fi
    ;;
  *)
    cat <<EOF
relay — elige a qué plataformas sale tu stream

  relay                     estado actual (qué está activo y qué transmite ahora)
  relay on  <plataforma>    activar   (twitch | kick | youtube | todas)
  relay off <plataforma>    desactivar
  relay solo kick youtube   activar solo esas y apagar las demás
  relay prueba on|off       modo prueba oculto de Twitch (bandwidthtest)
  relay clave <plataforma>  cambiar clave (se pide oculta)
  relay entrada             cambiar la clave con la que emite Escenaria (se pide oculta)
  relay url <plat> <url>    cambiar URL del servidor de una plataforma
  relay logs [plataforma]   últimos errores (claves ocultas)
  relay json                estado en JSON (para la app)

Los cambios se aplican al siguiente "Iniciar transmisión" en Escenaria.
EOF
    ;;
esac
RELAY_CLI
$SUDO chmod 755 "$BIN_DIR/relay"

# --- Permisos -------------------------------------------------------------------
$SUDO mkdir -p "$LOG_DIR"
if [ "$TEST_MODE" != "1" ]; then
  $SUDO chown "$OWNER:$NGINX_USER" "$DEST_JSON"
  $SUDO chown "$OWNER:$NGINX_USER" "$INGEST_KEY_FILE"
  $SUDO chmod 640 "$INGEST_KEY_FILE"
  $SUDO chmod 660 "$DEST_JSON"              # tu usuario edita, nginx lee; nadie más
  $SUDO chown "$NGINX_USER:$NGINX_USER" "$LOG_DIR"
  $SUDO chmod 2770 "$LOG_DIR"
  $SUDO usermod -aG "$NGINX_USER" "$OWNER"   # para leer logs con `relay logs`
fi

# --- 6. nginx: reemplazar bloque rtmp -----------------------------------------
BACKUP="$NGINX_CONF.antes-relay-$(date +%Y%m%d-%H%M%S)"
say "Respaldo de nginx.conf en $BACKUP"
$SUDO cp -p "$NGINX_CONF" "$BACKUP"
$SUDO chmod 600 "$BACKUP"   # puede llevar claves de emisión

# Con varios procesos de nginx, ffmpeg puede conectar a uno que no tiene el stream
# y quedarse esperando. rtmp_auto_push debería compartirlo, pero en pruebas falla a
# veces; con un solo proceso no ocurre y sobra capacidad, porque no se recodifica.
$SUDO sed -i -e '/^rtmp_auto_push /d' -e '/^rtmp {/,$d' "$NGINX_CONF"
if grep -qE '^\s*worker_processes\s' <<<"$CONF_TXT"; then
  $SUDO sed -i -E 's/^\s*worker_processes\s+[^;]+;/worker_processes 1;/' "$NGINX_CONF"
else
  $SUDO sed -i '1i worker_processes 1;' "$NGINX_CONF"
fi
$SUDO tee -a "$NGINX_CONF" >/dev/null <<EOF
rtmp_auto_push on;
rtmp {
  server {
    listen 1935;
    chunk_size 4096;

    application $APP {
      live on;
      record off;
      idle_streams off;   # al detener el stream, corta también los reenvíos
      allow play 127.0.0.1;
      deny play all;

      # Destinos: se eligen con el comando 'relay' (archivo $DEST_JSON)
      exec_kill_signal term;
      exec $RELAY_DIR/relay.sh \$app \$name;
    }
  }
}
EOF

if [ "$TEST_MODE" != "1" ]; then
  if $SUDO nginx -t 2>/dev/null; then
    $SUDO systemctl restart nginx
    say "nginx reiniciado con la nueva configuración."
  else
    warn "La configuración nueva falló; restaurando respaldo..."
    $SUDO cp "$BACKUP" "$NGINX_CONF"
    $SUDO nginx -t && $SUDO systemctl restart nginx
    die "Se restauró la configuración anterior. Revisa la salida de: sudo nginx -t"
  fi

  # --- 7. Cortafuegos interno ---------------------------------------------------
  # Las imágenes Ubuntu de Oracle rechazan todo menos SSH: la regla debe ir antes del REJECT.
  if command -v iptables >/dev/null 2>&1 && $SUDO iptables -S INPUT 2>/dev/null | grep -qE 'REJECT|DROP'; then
    if ! $SUDO iptables -C INPUT -p tcp --dport 1935 -j ACCEPT 2>/dev/null; then
      say "Abriendo el puerto 1935 en iptables..."
      $SUDO iptables -I INPUT 1 -p tcp --dport 1935 -j ACCEPT
    fi
    if command -v netfilter-persistent >/dev/null 2>&1; then
      $SUDO netfilter-persistent save >/dev/null 2>&1 || warn "No pude guardar la regla de iptables: se perderá al reiniciar."
    else
      warn "Falta netfilter-persistent: la regla de iptables se perderá al reiniciar."
    fi
  fi
fi

echo
say "¡Listo! Estado actual:"
RELAY_CONF="$DEST_JSON" LOG_DIR="$LOG_DIR" $SUDO "$BIN_DIR/relay" estado
echo
say "Datos para OBS (Ajustes → Emisión) o Escenaria (Multistream Relay). No los compartas:"
echo "  Servidor (URL):  rtmp://<IP o dominio de este servidor>/$APP"
if $SUDO test -s "$INGEST_KEY_FILE"; then
  echo "  Clave:           $($SUDO cat "$INGEST_KEY_FILE")"
else
  echo "  Clave:           la que ya usabas"
fi
echo "  Usuario SSH:     $OWNER"
echo
echo "Falta guardar tus claves: relay clave twitch | relay clave kick | relay clave youtube"
echo "y activar cada una con: relay on <plataforma>."
echo "Abre también el puerto TCP 1935 en el panel de tu proveedor (en Oracle: Security List)."
echo "Cierra la sesión SSH y vuelve a entrar para que 'relay logs' funcione sin sudo."
