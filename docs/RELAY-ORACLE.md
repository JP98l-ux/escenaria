# Tu propio relay gratis en Oracle Cloud

Emite a Twitch, Kick y YouTube a la vez subiendo una sola señal: tu PC la envía a un servidor tuyo y ese servidor la reparte.

```mermaid
flowchart LR
    pc["Tu PC<br>Escenaria u OBS"] -->|1 señal| relay["Tu relay<br>en Oracle"]
    relay --> Twitch
    relay --> Kick
    relay --> YouTube
```

A 6000 kbps, emitir directo a tres plataformas pide unos 18,5 Mbps de subida. Con el relay bastan unos 6,2 Mbps, y conviene algo de margen. El servidor copia el vídeo sin recodificarlo, así que no pierde calidad.

¿Prefieres no administrar un servidor? Escenaria también admite [servicios de multistream](RELAY.md#use-another-server) (en inglés).

**Pasos:** [cuenta y red](#1-crea-la-cuenta-y-la-red) · [servidor](#2-crea-el-servidor) · [puerto](#3-abre-el-puerto-1935) · [conexión](#4-conéctate-desde-windows) · [instalación](#5-instala-el-relay) · [claves](#6-guarda-las-claves-de-tus-plataformas) · [Escenaria](#7-configura-escenaria) · [prueba](#8-prueba-sin-que-nadie-te-vea) · [si algo falla](#si-algo-falla)

## Antes de empezar

- Windows 10 u 11 con Escenaria y PowerShell.
- Un teléfono y una tarjeta para registrarte en Oracle. Oracle indica que no hace cargos a la tarjeta si no pasas la cuenta a una de pago.
- Cuentas de Twitch, Kick y YouTube. **Activa ya los directos de YouTube:** la primera vez puede tardar 24 horas.

Los menús de Oracle aparecen aquí en inglés. En todos los comandos, cambia `203.0.113.10` por la IP de tu servidor.

## 1. Crea la cuenta y la red

1. Regístrate en [oracle.com/cloud/free](https://www.oracle.com/cloud/free/). Elige con cuidado la **Home Region**, porque los servidores gratuitos sólo se pueden crear ahí. Escoge la más cercana a ti.
2. En el menú, entra en **Networking → Virtual cloud networks**.
3. Pulsa **Start VCN Wizard** y elige **Create VCN with Internet Connectivity**. Ponle un nombre, por ejemplo `red-relay`, deja los demás valores y créala.

Haz este paso antes de crear el servidor: necesita la subred pública de esa red para tener una IP pública.

## 2. Crea el servidor

1. Ve a **Compute → Instances → Create instance** y ponle un nombre, por ejemplo `relay`.
2. **Image:** pulsa **Change image** y elige **Ubuntu 24.04**.
3. **Shape:** pulsa **Change shape** y elige una de estas dos:

   | Shape | Configuración | Cuándo |
   | --- | --- | --- |
   | `VM.Standard.A1.Flex` (Ampere) | 1 OCPU y 6 GB | Primera opción |
   | `VM.Standard.E2.1.Micro` (AMD) | Fija, 1 GB | Si no hay sitio en Ampere. Llega a 50 Mbps, suficiente para tres plataformas |

4. **Networking:** selecciona la red `red-relay` y su **subred pública** (public subnet). Marca **Automatically assign public IPv4 address**.
5. **Add SSH keys:** deja **Generate a key pair for me** y pulsa **Save Private Key**. Guarda bien ese archivo: es la llave para entrar al servidor.
6. Pulsa **Create**. Cuando ponga **Running**, copia su **Public IP address**.

> **Para no pagar:** el límite gratuito de Ampere es de 2 OCPU y 12 GB entre todos tus servidores, con 10 TB de salida al mes (diciembre de 2026). Tres plataformas a 6000 kbps gastan unos 8,3 GB por hora. Oracle ya ha cambiado estos límites alguna vez: consulta [los actuales](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm).

## 3. Abre el puerto 1935

Por este puerto entra tu emisión.

1. Ve a **Networking → Virtual cloud networks** y abre `red-relay`.
2. En **Security → Security Lists**, abre la lista de la subred pública (**Default Security List…**).
3. En **Security rules**, pulsa **Add Ingress Rules** y rellena estos campos:

   | Campo | Valor |
   | --- | --- |
   | Source CIDR | `0.0.0.0/0` |
   | IP Protocol | TCP |
   | Source Port Range | Vacío |
   | Destination Port Range | `1935` |

No borres la regla del puerto 22: con ella entras al servidor. Ubuntu en Oracle trae además su propio cortafuegos; el instalador abre ahí el puerto por ti.

## 4. Conéctate desde Windows

1. Crea la carpeta `C:\relay` y guarda en ella tu clave privada con el nombre `relay.key`.
2. Abre PowerShell y haz que sólo tu usuario pueda leer la clave. Si no, Windows la rechaza:

   ```powershell
   icacls C:\relay\relay.key /inheritance:r /grant:r "${env:USERNAME}:R"
   ```

3. Entra en el servidor. La primera vez pregunta si confías en él: escribe `yes`.

   ```powershell
   ssh -i C:\relay\relay.key ubuntu@203.0.113.10
   ```

## 5. Instala el relay

En la ventana conectada al servidor, descarga el instalador y ejecútalo:

```sh
curl -fsSLO https://raw.githubusercontent.com/JP98l-ux/escenaria/main/scripts/relay/install-relay.sh
bash install-relay.sh
```

Tarda unos minutos. Puedes leer antes [qué hace](../scripts/relay/install-relay.sh). Al terminar muestra dos datos que necesitas en el paso 7:

```text
Servidor (URL):  rtmp://<IP o dominio de este servidor>/live-xxxxxxxxxxxxxxxx
Clave:           xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx
```

**Guárdalos en privado:** quien los tenga puede emitir en tus canales. Después escribe `exit` y vuelve a entrar con el mismo comando `ssh`, para que se apliquen los permisos.

## 6. Guarda las claves de tus plataformas

| Plataforma | Dónde está la clave |
| --- | --- |
| Twitch | Panel de control del creador → Configuración → Transmisión |
| Kick | [dashboard.kick.com/stream](https://dashboard.kick.com/stream) → Channel → Stream URL and Key |
| YouTube | YouTube Studio → Crear → Emitir en directo → Emisión |

Ejecuta en el servidor el comando de cada plataforma que uses. Te pedirá la clave: pégala con clic derecho y pulsa Intro. No se ve nada mientras la pegas; es normal.

```sh
relay clave twitch
relay clave kick
relay clave youtube
```

Kick te da también una URL. El relay ya trae la que publica Kick en su ayuda (`rtmps://fa723fc1b171.global-contribute.live-video.net`). Si la tuya es distinta, guárdala con `:443/app/` al final:

```sh
relay url kick rtmps://TU-SERVIDOR.global-contribute.live-video.net:443/app/
```

## 7. Configura Escenaria

En **Ajustes → Emisión → Multistream Relay → Mi servidor**, rellena:

| Campo | Valor |
| --- | --- |
| Servidor | La IP pública |
| Usuario SSH | `ubuntu` |
| Ruta de la clave SSH privada | `C:\relay\relay.key` |
| URL de entrada | La URL del paso 5, con tu IP |
| Clave de emisión del relay | La clave del paso 5, no la de Twitch |

Pulsa **Conectar**: aparecen las plataformas con sus interruptores. Después activa **Emitir vía relay**.

En **Ajustes → Salida**, usa H.264 y 6000 kbps como máximo. Si tu subida no los sostiene, baja a 720p60 con unos 4500 kbps.

<details>
<summary>Si usas OBS</summary>

En **Ajustes → Emisión**, elige el servicio **Personalizado** y pon la URL y la clave del paso 5. En **Ajustes → Salida** (modo avanzado) y **Ajustes → Vídeo**:

| Ajuste | Valor |
| --- | --- |
| Codificador | H.264 (NVENC, AMD o x264). No uses HEVC ni AV1 |
| Control de frecuencia y tasa | CBR, 6000 kbps |
| Intervalo de fotogramas clave | 2 s (no lo dejes en 0) |
| Resolución y fps | Hasta 1920×1080 a 60 fps |
| Audio | AAC, 160 kbps, 48 kHz, estéreo |

Enciende y apaga las plataformas con los [comandos del servidor](#comandos-del-servidor).

</details>

## 8. Prueba sin que nadie te vea

1. En Multistream Relay, activa sólo **Twitch** y su **Modo prueba**.
2. En el panel **Destinos**, desactiva Instagram, TikTok, X y los verticales: esos salen directos desde tu PC y serían públicos.
3. Inicia la transmisión y espera unos 15 segundos.
4. Abre [inspector.twitch.tv](https://inspector.twitch.tv) con tu cuenta: ahí ves la prueba y su estabilidad.
5. Detén la transmisión.

Si ha ido bien, quita el modo prueba y activa las demás plataformas. **La siguiente transmisión ya será pública.** En YouTube, confirma en Studio que el directo ha empezado.

> **Reglas de Twitch:** permite emitir a la vez en otras plataformas si no tienes un contrato de exclusividad. Pide que la calidad en Twitch no sea menor y que no mandes a tus espectadores a ver el directo en otro sitio.

## Comandos del servidor

Escenaria ya enciende y apaga las plataformas. Estos comandos sirven para lo demás, o si usas OBS:

| Comando | Qué hace |
| --- | --- |
| `relay` | Muestra qué está activo y qué se emite ahora |
| `relay on kick` / `relay off kick` | Enciende o apaga una plataforma (`todas` para las tres) |
| `relay solo kick youtube` | Deja sólo esas y apaga las demás |
| `relay prueba on` / `relay prueba off` | Modo prueba de Twitch |
| `relay logs kick` | Últimos mensajes de una plataforma, sin claves |
| `relay clave twitch` | Cambia la clave de una plataforma |
| `relay entrada` | Cambia la clave con la que emites al relay |

Los cambios se aplican la próxima vez que inicies la transmisión, no a mitad del directo.

## Si algo falla

| Qué ves | Qué hacer |
| --- | --- |
| Oracle: `Out of host capacity` | No hay sitio para ese tipo de servidor. Prueba otro Availability Domain, usa la E2.1.Micro o inténtalo más tarde. |
| SSH: `UNPROTECTED PRIVATE KEY FILE` | Repite el comando `icacls` del paso 4. |
| SSH: `Permission denied (publickey)` | El usuario debe ser `ubuntu` y la clave, la que descargaste al crear este servidor. |
| SSH: `Connection timed out` | Revisa la IP, que el servidor esté en **Running**, que use la subred pública y que siga la regla del puerto 22. |
| Instalador: `Could not get lock` | Ubuntu se está actualizando solo. Espera cinco minutos y repite; no pierdes nada. |
| La emisión no conecta | En PowerShell: `Test-NetConnection 203.0.113.10 -Port 1935`. Si dice `False`, revisa el paso 3 y vuelve a ejecutar el instalador. |
| Conecta, pero no llega a ninguna plataforma | Casi siempre es la clave de entrada: si no coincide, el relay no reenvía. Lo dice `relay logs`. Comprueba también con `relay` que haya plataformas en ACTIVO. |
| Sólo falla una plataforma | Mira `relay logs` con su nombre y vuelve a guardar su clave. En Kick revisa la URL; en YouTube, que los directos estén habilitados. |
| Se ve con cortes en todas | Tu subida no alcanza. Baja la tasa de bits y usa cable de red. |

## Seguridad y mantenimiento

- No muestres en directo la URL, las claves ni `relay.key`. Si se filtra la clave de entrada, cámbiala con `relay entrada`; si es la de una plataforma, genera otra en su panel.
- Entre tu PC y el relay la señal viaja sin cifrar (`rtmp://`). Evita emitir desde redes wifi públicas.
- Oracle puede recuperar servidores gratuitos con muy poco uso durante 7 días. Comprueba que siga en **Running** antes de un directo importante.
- Actualiza Ubuntu de vez en cuando, nunca durante un directo: `sudo apt update && sudo apt upgrade`.
- Puedes repetir el paso 5 para actualizar el relay: conserva tus claves. Reinicia nginx, así que no lo hagas durante un directo.

## Qué se probó

El 22 de diciembre de 2026 se probó el instalador en Ubuntu 24.04 (x86) con destinos simulados: reenvío a los tres a la vez, conexión cifrada como la de Kick, reconexión, cierre al detener y rechazo de una clave incorrecta. Los pasos de la consola de Oracle siguen su documentación de esa fecha; los nombres de algunos botones pueden cambiar.

Fuentes: [recursos gratuitos de Oracle](https://docs.oracle.com/en-us/iaas/Content/FreeTier/freetier_topic-Always_Free_Resources.htm) · [cómo emitir en Kick](https://help.kick.com/en/articles/7066931-how-to-stream-on-kick-com)
