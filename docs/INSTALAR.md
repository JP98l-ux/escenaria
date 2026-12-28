# Instalar Escenaria

Necesitas Windows 10 u 11 de 64 bits y una tarjeta gráfica con codificación de vídeo H.264 (casi cualquiera de los últimos diez años, también las integradas).

## Instalar

1. Entra en [Releases](../../../releases/latest) y descarga `Escenaria-…-windows-x64.zip`.
2. Haz clic derecho en el zip → **Extraer todo…** y elige una carpeta, por ejemplo `Documentos`. No abras la app desde dentro del zip.
3. Entra en la carpeta `Escenaria` y abre `escenaria.exe`. Deja `WebView2Loader.dll` a su lado: lo necesitan las fuentes de página web.
4. Si aparece «Windows protegió su PC», pulsa **Más información → Ejecutar de todas formas**. Sale porque la app no está firmada. Hazlo sólo si la descargaste de este repositorio.

Para un acceso directo: clic derecho en `escenaria.exe` → **Anclar a Inicio**.

### Comprobar la descarga (opcional)

En PowerShell, en la carpeta de la descarga:

```powershell
Get-FileHash .\Escenaria-*-windows-x64.zip
```

El resultado debe coincidir con el del archivo `.sha256` publicado junto al zip (da igual mayúsculas o minúsculas).

## Primera emisión

1. **Ajustes → Emisión** (`Ctrl+,`): pega la clave de cada plataforma y actívala.
2. Pulsa **+** en Fuentes para añadir tu pantalla, una ventana, la cámara…
3. Mantén pulsado **Iniciar transmisión** hasta que se llene, o pulsa `Ctrl+Shift+S`. Para terminar, igual.

¿Vienes de OBS? Puedes importar tus escenas con **Importar escenas (OBS)…** en el panel Escenas.

El resto está en la [guía](GUIDE.md) (en inglés). Para emitir a varias plataformas subiendo una sola señal, monta [tu propio relay gratis en Oracle Cloud](RELAY-ORACLE.md) o usa un [servicio de multistream](RELAY.md#use-another-server) (en inglés).

## Actualizar

Al abrirse, Escenaria mira si hay una versión nueva. Si la hay, una ventana te cuenta qué trae y tú decides: **Actualizar y reiniciar**, **Más tarde** u **Omitir esta versión**. No se instala nada sin tu permiso, ni durante una emisión o grabación, y tus ajustes se conservan.

Para buscarla cuando quieras, o para que no lo haga al abrirse: **Ajustes → General**.

**A mano** (o si tienes una versión anterior a la 0.4.0): cierra Escenaria, extrae el zip nuevo y sustituye la carpeta anterior. Los ajustes no están en esa carpeta.

## Desinstalar

Borra la carpeta de la app. Para borrar también tus ajustes y claves, elimina `%APPDATA%\Escenaria` y `%LOCALAPPDATA%\Escenaria`.

## Si algo falla

- **La cámara o el micrófono no aparecen**: en Windows, **Configuración → Privacidad y seguridad**, permite el acceso a las aplicaciones de escritorio.
- **Las páginas web no se ven**: comprueba que `WebView2Loader.dll` está junto a `escenaria.exe`. En Windows 10 puede faltar además [WebView2 Runtime](https://developer.microsoft.com/microsoft-edge/webview2/).
- **Otra cosa**: el registro está en `%LOCALAPPDATA%\Escenaria\Logs\escenaria.log`. Revísalo antes de compartirlo.
